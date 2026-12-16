use super::participant::ParticipantId;
use serde::{Deserialize, Serialize};

/// Role of a participant within a room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Room host with moderation rights.
    Host,
    /// Regular room member.
    #[default]
    Member,
}

/// Outcome of a successful authentication: who the participant is and what they may do.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub struct Admission {
    /// Stable identity asserted by the auth hook, if any.
    pub identity: Option<ParticipantId>,
    /// Display name trusted by the server, if any.
    pub display_name: Option<String>,
    /// Role granted in the room.
    pub role: Role,
}

impl Admission {
    /// Admission without identity, as a regular member.
    pub fn anonymous() -> Self {
        Self {
            identity: None,
            display_name: None,
            role: Role::Member,
        }
    }

    /// Admission for a known identity, as a regular member.
    pub fn identified(identity: ParticipantId) -> Self {
        Self {
            identity: Some(identity),
            display_name: None,
            role: Role::Member,
        }
    }

    /// Sets the granted role.
    pub fn with_role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    /// Sets the trusted display name.
    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_is_member_without_identity() {
        assert_eq!(
            Admission::anonymous(),
            Admission {
                identity: None,
                display_name: None,
                role: Role::Member
            }
        );
    }

    #[test]
    fn identified_defaults_to_member() {
        let pid = ParticipantId::random();
        let admission = Admission::identified(pid);
        assert_eq!(admission.role, Role::Member);
        assert_eq!(admission.identity, Some(pid));
    }

    #[test]
    fn builders_set_role_and_name() {
        let admission = Admission::identified(ParticipantId::random())
            .with_role(Role::Host)
            .with_display_name("Awen");
        assert_eq!(admission.role, Role::Host);
        assert_eq!(admission.display_name.as_deref(), Some("Awen"));
    }

    #[test]
    fn role_wire_format() {
        assert_eq!(serde_json::to_string(&Role::Host).unwrap(), "\"host\"");
        assert_eq!(
            serde_json::from_str::<Role>("\"member\"").unwrap(),
            Role::Member
        );
    }
}
