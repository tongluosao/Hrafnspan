//! Network settings used by new account rendezvous attempts. Existing streams
//! retain their socket and configuration snapshot when the panel updates these.
use std::sync::{Arc, RwLock};

#[derive(Clone)]
pub struct NetworkSettings {
    pub stun: String,
    pub stun_alt: Option<String>,
    pub physical_only: bool,
    pub extra: Vec<hrafnspan_punch::ExtraEgress>,
}

#[derive(Clone)]
pub struct RuntimeNetwork(Arc<RwLock<NetworkSettings>>);

impl RuntimeNetwork {
    pub fn new(settings: NetworkSettings) -> Self {
        Self(Arc::new(RwLock::new(settings)))
    }

    pub fn snapshot(&self) -> NetworkSettings {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update(&self, json: &str) -> anyhow::Result<()> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            stun: String,
            stun_alt: Option<String>,
            physical_only: bool,
            extra: String,
        }
        let raw: Update = serde_json::from_str(json)?;
        let stun = raw.stun.trim();
        let stun = if stun.is_empty() {
            hrafnspan_punch::invitation::ACCOUNT_STUN
        } else {
            stun
        };
        let alternate = raw
            .stun_alt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        for address in std::iter::once(stun).chain(alternate) {
            let (host, port) = address
                .rsplit_once(':')
                .ok_or_else(|| anyhow::anyhow!("STUN 地址需要 host:port"))?;
            anyhow::ensure!(
                !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p != 0),
                "STUN 地址需要有效的 host:port"
            );
        }
        let extra = hrafnspan_punch::parse_extra_list(&raw.extra).map_err(anyhow::Error::msg)?;
        let next = NetworkSettings {
            stun: stun.into(),
            stun_alt: alternate.map(str::to_owned),
            physical_only: raw.physical_only,
            extra,
        };
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settings() -> RuntimeNetwork {
        RuntimeNetwork::new(NetworkSettings {
            stun: "127.0.0.1:3478".into(),
            stun_alt: None,
            physical_only: false,
            extra: vec![],
        })
    }
    #[test]
    fn updates_are_shared_but_existing_attempt_keeps_its_snapshot() {
        let settings = settings();
        let other = settings.clone();
        let active = settings.snapshot();
        settings.update(r#"{"stun":"stun.cloudflare.com:3478","stun_alt":null,"physical_only":true,"extra":"39.185.147.12#nat3"}"#).unwrap();
        assert_eq!(active.stun, "127.0.0.1:3478");
        assert!(active.extra.is_empty());
        let next = other.snapshot();
        assert_eq!(next.stun, "stun.cloudflare.com:3478");
        assert!(next.physical_only);
        assert_eq!(next.extra.len(), 1);
        settings
            .update(r#"{"stun":"","stun_alt":"","physical_only":false,"extra":""}"#)
            .unwrap();
        assert!(other.snapshot().extra.is_empty());
        assert_eq!(
            other.snapshot().stun,
            hrafnspan_punch::invitation::ACCOUNT_STUN
        );
    }
    #[test]
    fn malformed_update_leaves_previous_settings_intact() {
        let settings = settings();
        for json in [
            r#"{"stun":"bad","stun_alt":null,"physical_only":true,"extra":""}"#,
            r#"{"stun":"host:3478","stun_alt":null,"physical_only":true,"extra":"bad-ip"}"#,
            "{}",
        ] {
            assert!(settings.update(json).is_err());
            assert_eq!(settings.snapshot().stun, "127.0.0.1:3478");
            assert!(!settings.snapshot().physical_only);
        }
    }
}
