use super::{embedding::EmbeddingProvider, header_config::HeaderConfig};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub instance: String,
    pub header: HeaderConfig,
    pub retrieval: RetrievalConfig,
    pub backend: BackendConfig,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetrievalConfig {
    pub embedding: EmbeddingProvider,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_dir: Option<std::path::PathBuf>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackendConfig {
    pub name: BackendName,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rex: Option<RexConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RexConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<RexLinkConfig>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RexLinkRole {
    Holder,
    Attached,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RexLinkConfig {
    pub role: RexLinkRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub peer_instance: String,
    pub holder_dir: PathBuf,
    pub attached_dir: PathBuf,
}

impl RexLinkConfig {
    pub const INBOUND: &str = "peer-in.sock";
    pub const OUTBOUND: &str = "peer-out.sock";

    pub(crate) fn peer_name(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.peer_instance)
    }

    pub(crate) fn matches_peer_name(&self, name: &str) -> bool {
        !name.eq_ignore_ascii_case("peer")
            && (self.label.as_deref() == Some(name) || self.peer_instance == name)
    }

    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        match (self.role, self.label.as_deref()) {
            (RexLinkRole::Holder, Some(label)) if super::endpoint::valid_route_name(label) => {}
            (RexLinkRole::Attached, None) => {}
            _ => return Err(invalid_config("only a holder has an exact Rex host label")),
        }
        if !valid_instance(&self.peer_instance) {
            return Err(invalid_config("invalid peer zynk store instance"));
        }
        if [&self.holder_dir, &self.attached_dir]
            .into_iter()
            .any(|dir| !valid_forward_directory(dir))
        {
            return Err(invalid_config(
                "Rex carrier directories must be absolute, canonical Unix paths, short enough for both hosts, and without colons or controls",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendName {
    #[default]
    Rex,
}

#[derive(Clone, Debug)]
pub struct ConfigError {
    pub code: &'static str,
    pub message: String,
}

fn invalid_config(message: &str) -> ConfigError {
    ConfigError {
        code: "config_invalid",
        message: message.into(),
    }
}

pub(crate) fn valid_instance(instance: &str) -> bool {
    !instance.is_empty()
        && instance.len() <= 64
        && !matches!(instance, "." | "..")
        && instance
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn valid_forward_directory(dir: &Path) -> bool {
    const MAX_UNIX_PATH: usize = 103; // Darwin sockaddr_un, excluding the NUL.
    dir.is_absolute()
        && dir != Path::new("/")
        && dir
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        && dir.to_str().is_some_and(|name| {
            !name.contains(':')
                && !name.chars().any(char::is_control)
                && !name.split('/').any(|part| part == ".")
        })
        && dir.join(RexLinkConfig::OUTBOUND).as_os_str().len() <= MAX_UNIX_PATH
}

impl Default for Config {
    fn default() -> Self {
        Self {
            instance: "default".into(),
            header: HeaderConfig::default(),
            retrieval: RetrievalConfig::default(),
            backend: BackendConfig::default(),
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        if text.len() > super::MAX_REQUEST_BYTES {
            return Err(ConfigError {
                code: "config_invalid",
                message: "config exceeds 1 MiB".into(),
            });
        }
        let config: Self = toml::from_str(text).map_err(|e| ConfigError {
            code: "config_invalid",
            message: format!("{e}\nArchive any v3 config before creating a v4 config; no automatic conversion is performed."),
        })?;
        if !valid_instance(&config.instance) {
            return Err(ConfigError { code: "config_invalid", message: "instance must be 1-64 ASCII letters, digits, underscores, dots or hyphens, not . or ..".into() });
        }
        for (index, field) in config.header.fields.iter().enumerate() {
            if config.header.fields[..index].contains(field) {
                return Err(ConfigError {
                    code: "config_invalid",
                    message: "header fields must be unique".into(),
                });
            }
        }
        if config
            .retrieval
            .model_dir
            .as_ref()
            .is_some_and(|dir| !dir.is_absolute())
        {
            return Err(ConfigError {
                code: "config_invalid",
                message: "retrieval.model_dir must be an absolute provisioned local path".into(),
            });
        }
        if let Some(link) = config
            .backend
            .rex
            .as_ref()
            .and_then(|rex| rex.link.as_ref())
        {
            link.validate()?;
        }
        Ok(config)
    }

    pub fn assert_instance(&self, argument: Option<&str>) -> Result<(), ConfigError> {
        if argument.is_some_and(|argument| argument != self.instance) {
            return Err(ConfigError {
                code: "instance_mismatch",
                message: format!(
                    "--instance must equal the configured instance {:?}; it is not an override",
                    self.instance
                ),
            });
        }
        Ok(())
    }

    pub fn default_text() -> Result<String, ConfigError> {
        toml::to_string_pretty(&Self::default()).map_err(|e| ConfigError {
            code: "config_invalid",
            message: e.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3_link_config_is_opt_in_and_keeps_roles_and_socket_paths_explicit() {
        assert!(serde_json::to_value(Config::default()).unwrap()["backend"]
            .get("rex")
            .is_none());
        let holder = "[backend.rex.link]\nrole='holder'\nlabel='macmini'\npeer_instance='mac-test'\nholder_dir='/test/void'\nattached_dir='/test/mac'\n";
        let attached = "[backend.rex.link]\nrole='attached'\npeer_instance='void-test'\nholder_dir='/test/void'\nattached_dir='/test/mac'\n";
        for text in [holder, attached] {
            let parsed = Config::parse(text).unwrap();
            let round_trip = toml::to_string(&parsed).unwrap();
            assert!(Config::parse(&round_trip).is_ok());
        }
        for bad in [
            holder.replace("label='macmini'\n", ""),
            holder.replace("macmini", "ssh://macmini"),
            holder.replace("macmini", "-S"),
            attached.replace("role='attached'", "role='attached'\nlabel='void'"),
            holder.replace("/test/void", "relative"),
            holder.replace("/test/void", "/test/../void"),
            holder.replace("/test/void", "/test:123"),
            holder.replace("/test/void", &format!("/{}", "x".repeat(103))),
            holder.replace("mac-test", "../v3"),
        ] {
            assert_eq!(
                Config::parse(&bad).unwrap_err().code,
                "config_invalid",
                "{bad}"
            );
        }
    }

    #[test]
    fn config_model_directory_is_explicit_and_absolute_without_loading_a_model() {
        let config =
            Config::parse("[retrieval]\nembedding='fastembed'\nmodel_dir='/models/e5-small'\n")
                .expect("explicit local model directory is a zynk config setting");
        assert_eq!(
            serde_json::to_value(config).unwrap()["retrieval"]["model_dir"],
            "/models/e5-small"
        );
        assert!(Config::parse("[retrieval]\nmodel_dir='relative/model'\n").is_err());
    }

    #[test]
    fn config_accepts_only_the_current_rex_backend() {
        for name in ["herdr-core", "orca", "t3-code", "not-a-backend"] {
            let error = Config::parse(&format!("[backend]\nname='{name}'\n"))
                .expect_err("later adapters must not be advertised by config check");
            assert_eq!(error.code, "config_invalid");
        }
        Config::parse("[backend]\nname='rex'\n").unwrap();
    }

    #[test]
    fn config_defaults_are_explicit_and_round_trip_without_random_vectors() {
        let config = Config::parse(&Config::default_text().unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(config).unwrap(),
            serde_json::json!({
                "instance":"default",
                "header":{"style":"full","fields":["to","cwd","type","id","conversation","trace"]},
                "retrieval":{"embedding":"off"},"backend":{"name":"rex"}
            })
        );
    }

    #[test]
    fn config_parses_only_zynk_settings_and_explicit_opt_in() {
        let config = Config::parse("instance='test-instance'\n[header]\nstyle='compact'\nfields=['reply','note']\n[retrieval]\nembedding='fastembed'\n[backend]\nname='rex'\n").unwrap();
        assert_eq!(config.instance, "test-instance");
        assert_eq!(
            serde_json::to_value(config.header).unwrap(),
            serde_json::json!({"style":"compact","fields":["reply","note"]})
        );
        assert_eq!(config.retrieval.embedding, EmbeddingProvider::Fastembed);
    }

    #[test]
    fn config_refuses_retired_knobs_fake_providers_and_unknown_fields() {
        for text in [
            "verbose=true",
            "max_width=80",
            "[header]\nverbose=true",
            "[header]\nmax_width=80",
            "[header]\nfields=['sender_off']",
            "[header]\nfields=['to','to']",
            "[header]\nstyle='wide'",
            "[retrieval]\nembedding='fake'",
            "[backend]\nname='fake'",
            "[retrieval]\nbackfill=true",
            "instance='../v3'",
            "instance=''",
            "instance='..'",
        ] {
            assert!(
                Config::parse(text).is_err(),
                "unapproved config accepted: {text}"
            );
        }
    }

    #[test]
    fn config_instance_argument_is_an_assertion_never_an_override() {
        let config = Config::default();
        config.assert_instance(None).unwrap();
        config.assert_instance(Some("default")).unwrap();
        let error = config.assert_instance(Some("another")).unwrap_err();
        assert_eq!(error.code, "instance_mismatch");
        assert_eq!(config.instance, "default");
    }
}
