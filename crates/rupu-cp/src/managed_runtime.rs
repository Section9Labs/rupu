//! Identity of a managed control-plane process, never execution ownership.
//!
//! This identity alone conveys no execution ownership. Consumers must negotiate
//! the separate managed-drain contract before reviewing or stopping owned work.

use serde::Serialize;

pub const FEATURE: &str = "runtime.managed_process_identity.v1";

#[derive(Clone, Debug, Serialize)]
pub struct ManagedProcessIdentity {
    schema: &'static str,
    launch_id: String,
    pid: u32,
    scope: &'static str,
    execution_ownership: &'static str,
    drain: &'static str,
}

impl ManagedProcessIdentity {
    pub(crate) fn matches_launch(&self, launch_id: &str) -> bool {
        self.launch_id == launch_id && self.pid == std::process::id()
    }

    pub(crate) fn from_launch_id(launch_id: &str) -> Result<Self, &'static str> {
        // Match the CLI bootstrap's UUID spelling and bound before copying.
        let bytes = launch_id.as_bytes();
        if bytes.len() != 36
            || !bytes.iter().enumerate().all(|(index, byte)| {
                if [8, 13, 18, 23].contains(&index) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        {
            return Err("managed launch ID must be a UUID");
        }
        Ok(Self {
            schema: "rupu.managed_process_identity.v1",
            // Keep the exact bootstrap/header spelling, not a normalized alias.
            launch_id: launch_id.to_owned(),
            pid: std::process::id(),
            scope: "control_plane_process",
            execution_ownership: "not_recorded",
            drain: "unavailable",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_launch_identity_is_rejected_before_publication() {
        for value in [
            "",
            "not-a-uuid",
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18\n",
            "352b0b5b_8851-4c1c-9c91-5c347bdc2f18",
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f1z",
        ] {
            assert!(ManagedProcessIdentity::from_launch_id(value).is_err());
        }
    }

    #[test]
    fn identity_preserves_exact_bootstrap_spelling_and_real_process() {
        let id = "352B0B5B-8851-4C1C-9C91-5C347BDC2F18";
        let identity = ManagedProcessIdentity::from_launch_id(id).unwrap();
        let value = serde_json::to_value(identity).unwrap();
        assert_eq!(value["launch_id"], id);
        assert_eq!(value["pid"], std::process::id());
        assert_eq!(value["scope"], "control_plane_process");
        assert!(value.get("safe_to_stop").is_none());
        assert!(value.get("token").is_none());
    }
}
