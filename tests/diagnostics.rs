#![cfg(feature = "plugin")]
use magicmtn_sdk::plugin::{Operation, Outcome, Request, Response};
use std::{
    io::Write,
    process::{Command, Stdio},
};
#[test]
fn structured_local_errors_and_legacy_dispatch_remain_compatible() {
    for protocol in [1, 5] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_magicmtn-provider-apple-container"))
            .env_remove("MAGICMTN_APPLE_CONTAINER_NETWORK")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for (i, operation) in [
            Operation::Describe,
            Operation::SandboxCreate {
                egress: magicmtn_sdk::computer::EgressPolicy::Unrestricted,
                template: "/private/nonexistent-private-template/Dockerfile".into(),
                ttl_seconds: None,
            },
            Operation::Describe,
            Operation::Shutdown,
        ]
        .into_iter()
        .enumerate()
        {
            serde_json::to_writer(
                &mut input,
                &Request {
                    id: i as u64 + 1,
                    protocol_version: protocol,
                    provider: "apple-container".into(),
                    operation,
                },
            )
            .unwrap();
            writeln!(input).unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("private-template"));
        let replies: Vec<Response> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 4);
        if protocol == 5 {
            let Outcome::Failure(failure) = &replies[1].outcome else {
                panic!("missing structured failure")
            };
            failure.validate().unwrap();
            assert!(failure.diagnostics.action.is_some());
            assert!(!failure.error.retryable);
        } else {
            assert!(matches!(replies[1].outcome, Outcome::Error(_)));
            assert!(!text.contains("diagnostics"));
        }
        assert!(matches!(replies[2].outcome, Outcome::Ok(_)));
    }
}

#[test]
fn offerings_are_discovered_and_invalid_disk_is_rejected_before_launch() {
    use magicmtn_sdk::{computer::ComputerAllocation, plugin::Value};
    let mut child = Command::new(env!("CARGO_BIN_EXE_magicmtn-provider-apple-container"))
        .env_remove("MAGICMTN_APPLE_CONTAINER_NETWORK")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for (i, operation) in [
        Operation::Describe,
        Operation::ComputerCreate {
            egress: magicmtn_sdk::computer::EgressPolicy::Unrestricted,
            template: "image:test|00000000-0000-0000-0000-000000000000".into(),
            ttl_seconds: 60,
            allocation: ComputerAllocation {
                offering_id: "linux-1cpu-1gib".into(),
                disk_gib: 513,
            },
        },
        Operation::Shutdown,
    ]
    .into_iter()
    .enumerate()
    {
        serde_json::to_writer(
            &mut input,
            &Request {
                id: i as u64 + 1,
                protocol_version: 5,
                provider: "apple-container".into(),
                operation,
            },
        )
        .unwrap();
        writeln!(input).unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Response> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let Outcome::Ok(Value::Description(manifest)) = &replies[0].outcome else {
        panic!("missing manifest")
    };
    assert_eq!(
        manifest.capabilities.computer_offerings,
        magicmtn_provider_apple_container::computer_offerings()
    );
    assert_eq!(manifest.capabilities.computer_offerings.len(), 4);
    for disk_gib in [5, 10, 100] {
        assert!(manifest.capabilities.supports(&Operation::ComputerCreate {
            egress: magicmtn_sdk::computer::EgressPolicy::Unrestricted,
            template: "image:test".into(),
            ttl_seconds: 60,
            allocation: ComputerAllocation {
                offering_id: "linux-1cpu-1gib".into(),
                disk_gib
            }
        }));
    }
    let Outcome::Error(error) = &replies[1].outcome else {
        panic!("expected unsupported allocation error")
    };
    assert_eq!(
        error.code,
        magicmtn_sdk::plugin::ErrorCode::UnsupportedOperation
    );
}
