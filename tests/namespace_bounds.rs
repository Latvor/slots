use slots_allocator::grants::{Contract, GrantBinding, GrantError};
use slots_allocator::native::{BindError, Binding, MAX_NAMESPACE_BYTES};

fn limits() -> [String; 3] {
    ["q".repeat(256), "é".repeat(128), "界".repeat(85) + "x"]
}

#[test]
fn native_namespace_byte_limits() {
    assert_eq!(MAX_NAMESPACE_BYTES, 256);
    for name in limits() {
        assert_eq!(name.len(), 256);
        for position in 0..4 {
            let bind = |candidate: &str| {
                let mut fields = ["quota", "rotation", "demand", "stage"];
                fields[position] = candidate;
                let [quota, rotation, demand, stage] = fields;
                Binding::new(quota, rotation, demand, stage, "owner")
            };
            bind(&name).unwrap();
            assert!(
                matches!(bind(&format!("{name}a")), Err(BindError::InvalidBinding(_))),
                "native position {position} accepted 257 bytes or failed for another reason"
            );
        }
    }
}

fn contract() -> Contract {
    Contract {
        capacity_key: "capacity".into(),
        capacity_schema: "capacity/v1".into(),
        ticket_prefix: "ticket/".into(),
        launch_prefix: "launch/".into(),
        custody_prefix: "custody/".into(),
        custody_schema: "custody/v1".into(),
        agent_resource: "agent".into(),
        running_state: "running".into(),
        terminal_states: vec!["done".into()],
    }
}

#[test]
fn grant_namespace_byte_limits() {
    for name in limits() {
        assert_eq!(name.len(), 256);
        for position in 0..2 {
            let bind = |candidate: &str| {
                let mut fields = ["source", "receipt"];
                fields[position] = candidate;
                GrantBinding::new(fields[0], fields[1], "owner", contract())
            };
            bind(&name).unwrap();
            assert!(
                matches!(
                    bind(&format!("{name}a")),
                    Err(GrantError::InvalidBinding(_))
                ),
                "grant position {position} accepted 257 bytes or failed for another reason"
            );
        }
    }
}
