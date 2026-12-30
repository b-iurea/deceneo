//! The keys the gateway shows to llama-swap, one per node: a node that is
//! broken into gives away its own and no other.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderValue;
use deceneo_proto::{ModelId, NodeId};

/// Which key goes to which node. A node that has none here is sent none.
#[derive(Clone, Default)]
pub struct NodeKeys {
    keys: Arc<BTreeMap<NodeId, HeaderValue>>,
    /// Which nodes refuse theirs. llama-swap may do it for some models only.
    refused: Arc<Mutex<BTreeSet<(NodeId, ModelId)>>>,
}

/// Does not repeat the key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the llama-swap key of node {0} is empty or has characters that cannot be sent")]
pub struct UnusableKey(NodeId);

impl NodeKeys {
    pub fn new(keys: impl IntoIterator<Item = (NodeId, String)>) -> Result<Self, UnusableKey> {
        let keys = keys.into_iter().map(|(node, key)| {
            let value = HeaderValue::from_str(&format!("Bearer {key}")).ok();
            match value.filter(|_| !key.trim().is_empty()) {
                Some(mut value) => {
                    // Nothing that prints headers prints this one.
                    value.set_sensitive(true);
                    Ok((node, value))
                }
                None => Err(UnusableKey(node)),
            }
        });
        Ok(Self {
            keys: Arc::new(keys.collect::<Result<_, _>>()?),
            refused: Arc::default(),
        })
    }

    pub fn contains(&self, node: &NodeId) -> bool {
        self.keys.contains_key(node)
    }

    /// The `Authorization` for `node`.
    pub(crate) fn authorization(&self, node: &NodeId) -> Option<&HeaderValue> {
        self.keys.get(node)
    }

    /// Takes note of whether `node` lets the gateway use `model`. True if that
    /// is news: it is said in the log then, and not at every call.
    pub(crate) fn note(&self, node: &NodeId, model: &ModelId, refused: bool) -> bool {
        let mut known = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        let about = (node.clone(), model.clone());
        if refused {
            known.insert(about)
        } else {
            known.remove(&about)
        }
    }
}

/// The nodes, not their keys.
impl fmt::Debug for NodeKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NodeKeys")
            .field(&self.keys.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    #[test]
    fn keys_are_neither_printed_nor_accepted_when_they_cannot_be_sent() {
        let node = NodeId::new("node-a").unwrap();
        let keys = NodeKeys::new([(node.clone(), "s3cret".to_owned())]).unwrap();
        assert_eq!(keys.authorization(&node).unwrap(), "Bearer s3cret");
        let printed = format!("{keys:?} {:?}", keys.authorization(&node));
        assert!(printed.contains("node-a"), "{printed}");
        assert!(!printed.contains("s3cret"), "{printed}");

        for key in ["", "  ", "s3cret\n", "s3cret\u{e8}\r"] {
            let error = NodeKeys::new([(node.clone(), key.to_owned())]).unwrap_err();
            assert!(!error.to_string().contains("s3cret"), "{error}");
        }
    }
}
