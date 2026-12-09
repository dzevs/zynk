#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddingProvider {
    #[default]
    Off,
    Fastembed,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum EmbeddingModel {
    #[default]
    Off,
    Fastembed,
    #[cfg(test)]
    Fake,
}

impl EmbeddingModel {
    pub(crate) fn provider_name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Fastembed => "fastembed",
            #[cfg(test)]
            Self::Fake => "fake",
        }
    }

    pub(crate) fn id(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Fastembed => Some("multilingual-e5-small@1"),
            #[cfg(test)]
            Self::Fake => Some("fake@1"),
        }
    }
}

impl From<EmbeddingProvider> for EmbeddingModel {
    fn from(value: EmbeddingProvider) -> Self {
        match value {
            EmbeddingProvider::Off => Self::Off,
            EmbeddingProvider::Fastembed => Self::Fastembed,
        }
    }
}
pub const MODEL_BATCH_LIMIT: usize = 32;
pub const MODEL_BATCH_BYTES: usize = super::MAX_REQUEST_BYTES;
