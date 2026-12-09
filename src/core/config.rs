use super::{embedding::EmbeddingProvider, header_config::HeaderConfig};
use serde::{Deserialize, Serialize};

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
            message: e.to_string(),
        })?;
        if config.instance.is_empty()
            || config.instance.len() > 64
            || matches!(config.instance.as_str(), "." | "..")
            || !config
                .instance
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        {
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
