//! Bounded session-broker control messages. IDs and owner SIDs are route
//! selectors, never authorization credentials; the service rechecks each pick.
use crate::ProtoError;
use serde::{Deserialize, Serialize};

pub const MAX_WINDOWS_SESSIONS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsSessionTarget {
    pub id: u32,
    pub owner: String,
    /// WTS logon FILETIME, distinguishing a reused session ID after logoff.
    #[serde(with = "decimal_time")]
    pub logon_time: u64,
}

mod decimal_time {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&value.to_string())
        } else {
            serializer.serialize_u64(*value)
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        if deserializer.is_human_readable() {
            String::deserialize(deserializer)?
                .parse()
                .map_err(serde::de::Error::custom)
        } else {
            u64::deserialize(deserializer)
        }
    }
}

impl WindowsSessionTarget {
    pub fn valid(&self) -> bool {
        self.id != 0
            && self.owner.len() <= 184
            && self.owner.starts_with("S-1-")
            && self
                .owner
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'-' || b == b'S')
            && self.logon_time != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowsSessionState {
    Active,
    Disconnected,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowsSessionUnavailable {
    Busy,
    Locked,
    Starting,
    Inactive,
    NotAuthorized,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsSession {
    pub target: WindowsSessionTarget,
    pub username: String,
    pub domain: String,
    pub name: String,
    pub state: WindowsSessionState,
    pub locked: Option<bool>,
    pub selectable: bool,
    pub unavailable: Option<WindowsSessionUnavailable>,
}

impl WindowsSession {
    pub fn valid(&self) -> bool {
        let text = |s: &str, max| s.len() <= max && !s.chars().any(char::is_control);
        self.target.valid()
            && !self.username.is_empty()
            && text(&self.username, 256)
            && text(&self.domain, 256)
            && text(&self.name, 128)
            && (!self.selectable || self.state == WindowsSessionState::Active)
            && (!self.selectable || self.locked != Some(true))
            && self.selectable == self.unavailable.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsSessionOffer {
    pub target: WindowsSessionTarget,
    pub public_key: [u8; 32],
    pub device_id: [u8; 16],
}

impl WindowsSessionOffer {
    pub fn valid(&self) -> bool {
        self.target.valid() && self.public_key != [0; 32] && self.device_id != [0; 16]
    }
}

pub fn validate_catalog(entries: &[WindowsSession]) -> Result<(), ProtoError> {
    let mut ids = std::collections::HashSet::new();
    if entries.len() > MAX_WINDOWS_SESSIONS
        || entries
            .iter()
            .any(|e| !e.valid() || !ids.insert(e.target.id))
    {
        Err(ProtoError::InvalidFragment("Windows 会话目录无效".into()))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> WindowsSession {
        WindowsSession {
            target: WindowsSessionTarget {
                id: 1,
                owner: "S-1-5-21-100".into(),
                logon_time: 123,
            },
            username: "测试用户".into(),
            domain: "LAB".into(),
            name: "Console".into(),
            state: WindowsSessionState::Active,
            locked: Some(false),
            selectable: true,
            unavailable: None,
        }
    }
    #[test]
    fn catalog_rejects_duplicate_ids_and_invalid_route_owners() {
        let valid = sample();
        validate_catalog(std::slice::from_ref(&valid)).unwrap();
        assert!(validate_catalog(&[valid.clone(), valid.clone()]).is_err());
        let mut invalid = valid.clone();
        invalid.target.owner = "..\\other-user".into();
        assert!(validate_catalog(&[invalid]).is_err());
        let mut invalid = valid.clone();
        invalid.target.id = 0;
        assert!(validate_catalog(&[invalid]).is_err());
        let mut invalid = valid;
        invalid.state = WindowsSessionState::Disconnected;
        assert!(validate_catalog(&[invalid]).is_err());
    }
    #[test]
    fn relogin_changes_the_route_even_if_id_and_username_stay_the_same() {
        let first = sample().target;
        let later = WindowsSessionTarget {
            logon_time: 124,
            ..first.clone()
        };
        assert_ne!(first, later);
        assert!(validate_catalog(&[]).is_ok());
    }
    #[test]
    fn logon_filetime_keeps_precision_through_json_and_binary_ui_boundaries() {
        let target = WindowsSessionTarget {
            logon_time: 134_409_988_123_456_789,
            ..sample().target
        };
        let json = serde_json::to_string(&target).unwrap();
        assert!(json.contains("\"134409988123456789\""));
        assert_eq!(
            serde_json::from_str::<WindowsSessionTarget>(&json).unwrap(),
            target
        );
        let binary = postcard::to_allocvec(&target).unwrap();
        assert_eq!(
            postcard::from_bytes::<WindowsSessionTarget>(&binary).unwrap(),
            target
        );
    }
}
