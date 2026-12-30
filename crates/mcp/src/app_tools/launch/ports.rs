use std::collections::HashSet;

use error_stack::Report;
use serde_json::json;

use super::super::instance_count::InstanceCount;
use crate::brp_tools::{MAX_VALID_PORT, Port};
use crate::error::{Error, Result};

const DEFAULT_RENDER_PORT: Port = Port(15703);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InstancePorts {
    pub(super) main: Port,
    pub(super) render: Option<Port>,
}

impl InstancePorts {
    pub(super) fn endpoints(self) -> impl Iterator<Item = (&'static str, Port)> {
        std::iter::once(("Main", self.main)).chain(self.render.map(|port| ("Render", port)))
    }

    pub(super) fn ready(self, [main, render]: [bool; 2]) -> bool {
        main && (self.render.is_none() || render)
    }
}

pub(super) struct LaunchPorts {
    pub(super) instances: Vec<InstancePorts>,
    pub(super) override_env: bool,
    pub(super) require_all: bool,
}

pub(super) fn plan_ports(
    main: Option<Port>,
    render: Option<Port>,
    from_config: bool,
    count: InstanceCount,
    headless: bool,
) -> Result<LaunchPorts> {
    if from_config && main.is_none() {
        return Err(port_parameter_error(
            "port",
            "ports_from_config=true requires port",
        ));
    }
    if headless && render.is_some() {
        return Err(port_parameter_error(
            "render_port",
            "headless=true does not use render_port",
        ));
    }
    if !headless && from_config && render.is_none() {
        return Err(port_parameter_error(
            "render_port",
            "ports_from_config=true requires render_port",
        ));
    }
    let render_port = match (main, render) {
        _ if headless => None,
        (None, None) => Some(DEFAULT_RENDER_PORT),
        (Some(main), Some(render)) if main == render => {
            return Err(port_parameter_error(
                "render_port",
                "Main and Render ports must differ",
            ));
        }
        (Some(_), Some(render)) => Some(render),
        (Some(main), None) => Some(offset_port("Render", main, 1, 1)?),
        (None, Some(_)) => {
            return Err(port_parameter_error("port", "render_port requires port"));
        }
    };
    let base = InstancePorts {
        main: main.unwrap_or_default(),
        render: render_port,
    };

    Ok(LaunchPorts {
        instances: allocate_instances(base, count)?,
        override_env: *count > 1 || (main.is_some() && !from_config),
        require_all: headless || *count > 1 || render.is_some(),
    })
}

fn port_parameter_error(field: &str, message: &str) -> Report<Error> {
    Error::tool_call_failed_with_details(
        message,
        json!({"stage":"parameter_validation", "field":field}),
    )
    .into()
}

fn allocate_instances(base: InstancePorts, count: InstanceCount) -> Result<Vec<InstancePorts>> {
    let mut used = HashSet::with_capacity(usize::from(*count) * 2);
    let mut instances = Vec::with_capacity(usize::from(*count));
    let mut offset = 0;

    for instance in 1..=*count {
        loop {
            let main = offset_port("Main", base.main, offset, instance)?;
            let render = base
                .render
                .map(|port| offset_port("Render", port, offset, instance))
                .transpose()?;
            offset += 1;
            if used.contains(&main) || render.is_some_and(|port| used.contains(&port)) {
                continue;
            }
            used.insert(main);
            used.extend(render);
            instances.push(InstancePorts { main, render });
            break;
        }
    }

    Ok(instances)
}

fn offset_port(endpoint: &str, base: Port, offset: u32, instance: u16) -> Result<Port> {
    let port = u32::from(*base) + offset;
    u16::try_from(port)
        .ok()
        .and_then(|port| Port::try_from(port).ok())
        .ok_or_else(|| Error::tool_call_failed_with_details(
            format!("Instance {instance} {endpoint} port {port} is outside the allowed range (maximum {MAX_VALID_PORT})"),
            json!({"stage":"port_allocation", "instance":instance, "endpoint":endpoint, "port":port}),
        ).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_config_checks_only_main_even_at_the_port_limit() {
        let port = Port(MAX_VALID_PORT);
        let plan = plan_ports(Some(port), None, true, InstanceCount(1), true).unwrap();
        assert!(!plan.override_env);
        assert!(plan.require_all);
        assert_eq!(
            plan.instances[0].endpoints().collect::<Vec<_>>(),
            [("Main", port)]
        );
        assert!(plan.instances[0].ready([true, false]));
        assert!(!plan.instances[0].ready([false, true]));
    }

    #[test]
    fn headless_instances_use_consecutive_main_ports() {
        let plan = plan_ports(None, None, false, InstanceCount(3), true).unwrap();
        assert!(plan.override_env);
        assert_eq!(
            plan.instances
                .iter()
                .map(|ports| (ports.main.0, ports.render))
                .collect::<Vec<_>>(),
            [(15702, None), (15703, None), (15704, None)]
        );
        assert!(
            plan_ports(
                Some(Port(MAX_VALID_PORT)),
                None,
                false,
                InstanceCount(2),
                true
            )
            .is_err()
        );
    }

    #[test]
    fn headless_rejects_a_render_override() {
        let Err(error) = plan_ports(
            Some(Port(9000)),
            Some(Port(9001)),
            false,
            InstanceCount(1),
            true,
        ) else {
            panic!("headless launch accepted a render port");
        };
        match error.current_context() {
            Error::ToolCall {
                details: Some(details),
                ..
            } => assert_eq!(
                details,
                &json!({"stage":"parameter_validation","field":"render_port"})
            ),
            other => panic!("expected structured parameter error, got {other}"),
        }
    }

    #[test]
    fn launch_port_plan_distinguishes_default_app_config_and_overrides() {
        let default = plan_ports(None, None, false, InstanceCount(1), false).unwrap();
        assert_eq!(
            default.instances,
            [InstancePorts {
                main: Port(15702),
                render: Some(Port(15703))
            }]
        );
        assert!(!default.override_env);
        assert!(!default.require_all);
        assert!(!default.instances[0].ready([true, false]));
        assert!(default.instances[0].ready([true, true]));

        let app = plan_ports(
            Some(Port(9000)),
            Some(Port(9010)),
            true,
            InstanceCount(1),
            false,
        )
        .unwrap();
        assert_eq!(
            app.instances,
            [InstancePorts {
                main: Port(9000),
                render: Some(Port(9010))
            }]
        );
        assert!(!app.override_env);
        assert!(app.require_all);

        let explicit = plan_ports(Some(Port(9000)), None, false, InstanceCount(1), false).unwrap();
        assert_eq!(
            explicit.instances,
            [InstancePorts {
                main: Port(9000),
                render: Some(Port(9001))
            }]
        );
        assert!(explicit.override_env);
    }

    #[test]
    fn launch_port_plan_allocates_unique_adjacent_and_nonadjacent_pairs() {
        let default = plan_ports(None, None, false, InstanceCount(3), false).unwrap();
        assert_eq!(
            default
                .instances
                .iter()
                .map(|pair| (pair.main.0, pair.render.unwrap().0))
                .collect::<Vec<_>>(),
            [(15702, 15703), (15704, 15705), (15706, 15707)]
        );
        assert!(default.override_env);

        let app = plan_ports(
            Some(Port(9000)),
            Some(Port(9002)),
            true,
            InstanceCount(5),
            false,
        )
        .unwrap();
        assert_eq!(
            app.instances
                .iter()
                .map(|pair| (pair.main.0, pair.render.unwrap().0))
                .collect::<Vec<_>>(),
            [
                (9000, 9002),
                (9001, 9003),
                (9004, 9006),
                (9005, 9007),
                (9008, 9010)
            ]
        );
        assert!(app.override_env);
    }

    #[test]
    fn launch_port_plan_rejects_incomplete_duplicate_and_out_of_range_pairs() {
        let a = Some(Port(9000));
        let high = Some(Port(MAX_VALID_PORT));
        for (main, render, from_config, count) in [
            (None, None, true, 1),
            (a, None, true, 1),
            (None, a, false, 1),
            (a, a, false, 1),
            (high, None, false, 1),
            (Some(Port(MAX_VALID_PORT - 1)), high, false, 2),
        ] {
            assert!(plan_ports(main, render, from_config, InstanceCount(count), false).is_err());
        }
    }
}
