use super::message::{lowercase_hex_sha256, Party};

pub(crate) fn valid_route_name(name: &str) -> bool {
    !name.starts_with('-') && valid_peer_host_id(name)
}

pub(crate) fn valid_peer_host_id(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointKey {
    pub backend_host_id: String,
    pub backend_instance_id: String,
    pub backend: String,
    pub endpoint_id: String,
    pub generation: String,
}

impl EndpointKey {
    pub fn address(&self) -> String {
        format!(
            "{}/{}/{}",
            self.backend_host_id, self.backend, self.endpoint_id
        )
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        for value in [
            &self.backend_host_id,
            &self.backend_instance_id,
            &self.backend,
            &self.endpoint_id,
            &self.generation,
        ] {
            if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
                return Err(
                    "endpoint fields must be nonempty bounded identifiers without controls",
                );
            }
        }
        Ok(())
    }

    pub fn anchor_id(&self) -> String {
        let fields = [
            &self.backend_host_id,
            &self.backend_instance_id,
            &self.backend,
            &self.endpoint_id,
            &self.generation,
        ];
        let mut encoded = Vec::new();
        for field in fields {
            encoded.extend_from_slice(&(field.len() as u64).to_be_bytes());
            encoded.extend_from_slice(field.as_bytes());
        }
        format!("ep_{}", lowercase_hex_sha256(&encoded))
    }

    pub(crate) fn validate_party(&self, party: &Party) -> Result<(), &'static str> {
        let address = self.address();
        if party.pane.as_deref() != Some(address.as_str())
            || party.terminal_id.as_deref() != Some(self.anchor_id().as_str())
            || party.host.as_deref() != Some(self.backend_host_id.as_str())
            || party.backend.as_deref() != Some(self.backend.as_str())
            || party.endpoint.as_deref() != Some(self.endpoint_id.as_str())
            || party.generation.as_deref() != Some(self.generation.as_str())
        {
            return Err("endpoint key and party address or anchor differ");
        }
        Ok(())
    }

    pub(crate) fn party(&self, agent: Option<String>) -> Party {
        Party {
            agent,
            pane: Some(self.address()),
            terminal_id: Some(self.anchor_id()),
            host: Some(self.backend_host_id.clone()),
            backend: Some(self.backend.clone()),
            endpoint: Some(self.endpoint_id.clone()),
            generation: Some(self.generation.clone()),
            ..Party::default()
        }
    }
}

// A target is resolved by an adapter, never by a caller-supplied verified bit.
#[derive(Clone, Debug)]
pub struct ResolvedTarget {
    key: EndpointKey,
    party: Party,
    rex: Option<crate::adapters::rex::PinnedTerminal>,
    catalog_address_labels: Option<Vec<String>>,
}

impl ResolvedTarget {
    pub(crate) fn from_rex(
        proof: crate::adapters::rex::RexTargetProof,
    ) -> Result<Self, &'static str> {
        let (key, party, rex) = proof.into_parts();
        let resolved = Self {
            key,
            party,
            rex: Some(rex),
            catalog_address_labels: None,
        };
        resolved.validate()?;
        Ok(resolved)
    }
    #[cfg(test)]
    pub(crate) fn from_backend(key: EndpointKey, mut party: Party) -> Result<Self, &'static str> {
        if party.pane.is_none() {
            party.pane = Some(key.address());
        }
        let resolved = Self {
            key,
            party,
            rex: None,
            catalog_address_labels: None,
        };
        resolved.validate()?;
        Ok(resolved)
    }
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        self.key.validate()?;
        self.key.validate_party(&self.party)
    }
    pub fn key(&self) -> &EndpointKey {
        &self.key
    }
    pub fn party(&self) -> &Party {
        &self.party
    }

    pub(crate) fn rex_pin(&self) -> Option<&crate::adapters::rex::PinnedTerminal> {
        self.rex.as_ref()
    }

    pub(crate) fn with_catalog_address_labels(mut self, labels: Vec<String>) -> Self {
        self.catalog_address_labels = Some(labels);
        self
    }

    pub(crate) fn catalog_address_is_free(&self, address: &str) -> bool {
        self.catalog_address_labels
            .as_ref()
            .is_some_and(|labels| !labels.iter().any(|label| label == address))
    }
}

#[cfg(test)]
pub(crate) fn fixture_key(id: &str) -> EndpointKey {
    EndpointKey {
        backend_host_id: "host".into(),
        backend_instance_id: "backend-run".into(),
        backend: "rex".into(),
        endpoint_id: id.into(),
        generation: format!("root-{id}-birth-1"),
    }
}

#[cfg(test)]
pub(crate) fn fixture_target(id: &str) -> ResolvedTarget {
    let key = fixture_key(id);
    ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into()))).unwrap()
}
