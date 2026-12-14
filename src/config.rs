use anyhow::{Context, Result, bail};
use jiff::tz::TimeZone;

/// Runtime configuration, read once at startup. Fields are added as later
/// steps start using them (access token, ...).
/// No `Debug`: it holds secrets that must never reach the logs.
pub struct Config {
    pub port: u16,
    /// Key for webhook signature verification.
    pub channel_secret: String,
    /// Bearer token for outbound API calls (reply/push).
    pub channel_access_token: String,
    pub database_url: String,
    /// Natural-language input is disabled without it.
    pub openai_api_key: Option<String>,
    pub openai_model: String,
    /// `OPENAI_REASONING_EFFORT`, one of [`crate::ai::EFFORTS`].
    pub openai_reasoning_effort: String,
    /// Long-term memory (Mem0) is disabled without it.
    pub mem0_api_key: Option<String>,
    /// Defaults to the Mem0 Platform (https://api.mem0.ai).
    pub mem0_base_url: Option<String>,
    /// `ACCOUNT_MAP_OVERRIDE`: (line_user_id, person slug) pairs, the only way
    /// to rebind an already-bound account. Applied at startup.
    pub account_overrides: Vec<(String, String)>,
    /// `None` means pairing mode: the bot serves no group and only logs the
    /// group id it is invited to.
    pub allowed_group_id: Option<String>,
    /// Business time zone; all "today" / due-time logic is computed in it.
    pub tz: TimeZone,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Parses config from any key lookup, so tests need not mutate the
    /// process environment (`set_var` is `unsafe` in edition 2024).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        // Values are trimmed (pasted into Railway's UI with stray spaces) and
        // empty ones count as unset (`.env` files carry `KEY=` placeholders).
        let get = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };

        let port = match get("PORT") {
            Some(v) => v.parse().with_context(|| format!("invalid PORT: {v:?}"))?,
            None => 8080,
        };

        let channel_secret =
            get("LINE_CHANNEL_SECRET").context("LINE_CHANNEL_SECRET is required")?;

        let channel_access_token =
            get("LINE_CHANNEL_ACCESS_TOKEN").context("LINE_CHANNEL_ACCESS_TOKEN is required")?;
        let openai_api_key = get("OPENAI_API_KEY");
        let openai_model =
            get("OPENAI_MODEL").unwrap_or_else(|| crate::ai::DEFAULT_MODEL.to_owned());
        let openai_reasoning_effort = match get("OPENAI_REASONING_EFFORT") {
            Some(v) => {
                let v = v.to_ascii_lowercase();
                if !crate::ai::EFFORTS.contains(&v.as_str()) {
                    bail!(
                        "OPENAI_REASONING_EFFORT must be one of {:?}, got {v:?}",
                        crate::ai::EFFORTS
                    );
                }
                v
            }
            None => crate::ai::DEFAULT_EFFORT.to_owned(),
        };
        let mem0_api_key = get("MEM0_API_KEY");
        let mem0_base_url = get("MEM0_BASE_URL");
        let database_url = get("DATABASE_URL").context("DATABASE_URL is required")?;

        // JSON object {"U...": "jonathan"}. Slugs are checked against the DB
        // when applied, since persons live there; ids are checked here so a
        // pasted group id or blank key can't become a mention target.
        let mut account_overrides = Vec::new();
        if let Some(json) = get("ACCOUNT_MAP_OVERRIDE") {
            let map: std::collections::BTreeMap<String, String> = serde_json::from_str(&json)
                .context("ACCOUNT_MAP_OVERRIDE must be a JSON object of line_user_id -> slug")?;
            for (id, slug) in map {
                let (id, slug) = (id.trim().to_owned(), slug.trim().to_owned());
                if !id.starts_with('U') || slug.is_empty() {
                    bail!(
                        "ACCOUNT_MAP_OVERRIDE: expected \"U...\": \"<slug>\", got {id:?}: {slug:?}"
                    );
                }
                if account_overrides.iter().any(|(seen, _)| *seen == id) {
                    bail!("ACCOUNT_MAP_OVERRIDE: duplicate line_user_id {id:?}");
                }
                account_overrides.push((id, slug));
            }
        }

        let tz_name = get("TZ_NAME").unwrap_or_else(|| "Asia/Taipei".to_owned());
        let tz =
            TimeZone::get(&tz_name).with_context(|| format!("unknown TZ_NAME: {tz_name:?}"))?;

        let allowed_group_id = get("ALLOWED_GROUP_ID");
        if let Some(id) = &allowed_group_id {
            // LINE group ids are "C" + 32 hex chars; catching a pasted user id
            // ("U...") or room id here beats silently ignoring every event.
            if !id.starts_with('C') {
                bail!("ALLOWED_GROUP_ID must be a LINE group id (starts with 'C'), got {id:?}");
            }
        }

        Ok(Self {
            port,
            channel_secret,
            channel_access_token,
            database_url,
            openai_api_key,
            openai_model,
            openai_reasoning_effort,
            mem0_api_key,
            mem0_base_url,
            account_overrides,
            allowed_group_id,
            tz,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse(pairs: &[(&str, &str)]) -> Result<Config> {
        // Required keys get a default; `pairs` may override or blank them.
        let map: HashMap<String, String> = [
            ("LINE_CHANNEL_SECRET", "secret"),
            ("LINE_CHANNEL_ACCESS_TOKEN", "token"),
            ("DATABASE_URL", "postgres://localhost/x"),
        ]
        .iter()
        .chain(pairs)
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn defaults_when_unset() {
        let c = parse(&[]).unwrap();
        assert_eq!(c.port, 8080);
        assert_eq!(c.tz.iana_name(), Some("Asia/Taipei"));
        assert!(
            c.allowed_group_id.is_none(),
            "unset group id means pairing mode"
        );
    }

    #[test]
    fn empty_values_count_as_unset() {
        let c = parse(&[("PORT", ""), ("ALLOWED_GROUP_ID", "  "), ("TZ_NAME", "")]).unwrap();
        assert_eq!(c.port, 8080);
        assert!(c.allowed_group_id.is_none());
    }

    #[test]
    fn values_are_trimmed() {
        let c = parse(&[
            ("PORT", " 3000 "),
            ("ALLOWED_GROUP_ID", " C0123\n"),
            ("TZ_NAME", " Asia/Taipei "),
        ])
        .unwrap();
        assert_eq!(c.port, 3000);
        assert_eq!(c.allowed_group_id.as_deref(), Some("C0123"));
        assert_eq!(c.tz.iana_name(), Some("Asia/Taipei"));
    }

    #[test]
    fn reads_values() {
        let c = parse(&[
            ("PORT", "3000"),
            ("ALLOWED_GROUP_ID", "C0123"),
            ("TZ_NAME", "UTC"),
        ])
        .unwrap();
        assert_eq!(c.port, 3000);
        assert_eq!(c.allowed_group_id.as_deref(), Some("C0123"));
        assert_eq!(c.tz.iana_name(), Some("UTC"));
    }

    #[test]
    fn rejects_bad_values() {
        assert!(parse(&[("PORT", "abc")]).is_err());
        assert!(parse(&[("TZ_NAME", "Mars/Olympus")]).is_err());
        assert!(parse(&[("ALLOWED_GROUP_ID", "U0123")]).is_err());
        assert!(parse(&[("LINE_CHANNEL_SECRET", " ")]).is_err());
        assert!(parse(&[("DATABASE_URL", "")]).is_err());
        assert!(parse(&[("LINE_CHANNEL_ACCESS_TOKEN", "")]).is_err());
        assert!(parse(&[("ACCOUNT_MAP_OVERRIDE", "[1]")]).is_err());
        for bad in [
            r#"{"":"vicky"}"#,
            r#"{"Cgroup":"vicky"}"#,
            r#"{"U1":" "}"#,
            r#"{"U1":"vicky"," U1":"jonathan"}"#,
        ] {
            assert!(parse(&[("ACCOUNT_MAP_OVERRIDE", bad)]).is_err(), "{bad}");
        }
    }

    #[test]
    fn openai_settings_are_optional() {
        let c = parse(&[]).unwrap();
        assert!(c.openai_api_key.is_none());
        assert_eq!(c.openai_model, "gpt-6-luna");
        let c = parse(&[("OPENAI_API_KEY", "sk-x"), ("OPENAI_MODEL", "gpt-6.2-sol")]).unwrap();
        assert_eq!(c.openai_api_key.as_deref(), Some("sk-x"));
        assert_eq!(c.openai_model, "gpt-6.2-sol");
    }

    #[test]
    fn reasoning_effort_defaults_to_medium() {
        assert_eq!(parse(&[]).unwrap().openai_reasoning_effort, "medium");
        let c = parse(&[("OPENAI_REASONING_EFFORT", " High ")]).unwrap();
        assert_eq!(c.openai_reasoning_effort, "high");
        assert!(parse(&[("OPENAI_REASONING_EFFORT", "turbo")]).is_err());
    }

    #[test]
    fn parses_account_overrides() {
        assert!(parse(&[]).unwrap().account_overrides.is_empty());
        let c = parse(&[(
            "ACCOUNT_MAP_OVERRIDE",
            r#"{"U2":" vicky ","U1":"jonathan"}"#,
        )])
        .unwrap();
        assert_eq!(
            c.account_overrides,
            [
                ("U1".into(), "jonathan".into()),
                ("U2".into(), "vicky".into())
            ]
        );
    }
}
