//! Whether the copies of the registry of the other nodes hold a change: the question a
//! node asks every other before it answers a change that takes rights away, and its answer
//! ([`crate::copies`]).

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::future::join_all;
use urd_ca::NodeId;
use urd_env::Env;

use super::Node;
use super::pb;
use crate::copies::{Boxed, Others};

/// The most a node waits for its copy to hold a change before it answers.
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(10);

/// What asks the other nodes over the links of `node`.
pub(crate) struct OverLinks<E: Env> {
    node: Weak<Node<E>>,
}

impl<E: Env> OverLinks<E> {
    /// The questions of `node`.
    pub(crate) fn new(node: &Arc<Node<E>>) -> Arc<Self> {
        Arc::new(Self {
            node: Arc::downgrade(node),
        })
    }
}

impl<E: Env> Others for OverLinks<E> {
    fn confirm(
        &self,
        nodes: Vec<(u64, String)>,
        revision: u64,
        within: Duration,
    ) -> Boxed<'_, BTreeSet<u64>> {
        Box::pin(async move {
            let Some(node) = self.node.upgrade() else {
                return BTreeSet::new();
            };
            let within_ms = u64::try_from(within.as_millis()).unwrap_or(u64::MAX);
            let asked = nodes.into_iter().map(|(id, address)| {
                let node = Arc::clone(&node);
                async move {
                    let client = node.client(&address, NodeId::new(id)).ok()?;
                    let answer = client
                        .copied(pb::CopiedRequest {
                            revision,
                            within_ms,
                            ..Default::default()
                        })
                        .await
                        .ok()?
                        .into_owned();
                    (answer.revision >= revision).then_some(id)
                }
            });
            join_all(asked).await.into_iter().flatten().collect()
        })
    }
}
