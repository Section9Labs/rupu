//! Admission for foreground producer work inside a managed control plane.
//!
//! A dropped future never fabricates completion: its intent remains unresolved.
use std::future::Future;

use rupu_runtime::managed_work::{self, Context, OwnerStamp};

pub(crate) struct AdmittedProducer {
    owner: Option<(Context, OwnerStamp)>,
}

impl AdmittedProducer {
    /// Admit synchronously before a fire-and-forget API acknowledges acceptance.
    /// No filesystem lease remains held when the caller creates its task.
    pub(crate) fn begin(kind: &str) -> anyhow::Result<Self> {
        let Some(parent) = Context::current()? else {
            return Ok(Self { owner: None });
        };
        let target = format!("producer_{}", ulid::Ulid::new());
        let mut admitted = parent.begin(kind, &target)?;
        let stamp = admitted.stamp().clone();
        let context = admitted.context();
        admitted.set_running(Some(std::process::id()))?;
        drop(admitted);
        Ok(Self {
            owner: Some((context, stamp)),
        })
    }

    pub(crate) async fn run<T>(
        self,
        work: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let context = self.owner.as_ref().map(|(context, _)| context.clone());
        let result = managed_work::scope(context, work).await;
        if let Some((context, stamp)) = self.owner {
            // A return is a fact about this producer, not its descendants.
            context
                .finish_observed(
                    &stamp,
                    if result.is_ok() {
                        "execution_returned"
                    } else {
                        "failed"
                    },
                )
                .await?;
        }
        result
    }
}

/// Admit before polling `work` and explicitly carry Some/None into descendants.
pub(crate) async fn run<T>(
    kind: &str,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    AdmittedProducer::begin(kind)?.run(work).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    fn context(root: &std::path::Path) -> Context {
        Context::activate(root, "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap()
    }

    #[tokio::test]
    async fn fenced_producer_is_refused_before_work_is_polled() {
        let temp = tempfile::tempdir().unwrap();
        let context = context(temp.path());
        context.fence().unwrap();
        let polled = AtomicBool::new(false);
        let result = managed_work::scope(
            Some(context.clone()),
            run("cron_tick", async {
                polled.store(true, Ordering::SeqCst);
                Ok(())
            }),
        )
        .await;
        assert!(result.is_err());
        assert!(!polled.load(Ordering::SeqCst));
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 0);
    }

    #[tokio::test]
    async fn accepted_background_work_keeps_its_exact_parent_scope() {
        let temp = tempfile::tempdir().unwrap();
        let context = context(temp.path());
        let admitted = managed_work::scope(Some(context.clone()), async {
            AdmittedProducer::begin("cron_request").unwrap()
        })
        .await;
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 1);
        let target = admitted.owner.as_ref().unwrap().1.intent_id.clone();
        let observed =
            tokio::spawn(admitted.run(async { Ok(Context::current()?.unwrap().parent_intent) }))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(observed.as_deref(), Some(target.as_str()));
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 0);
    }

    #[tokio::test]
    async fn dropped_running_producer_remains_unresolved() {
        let temp = tempfile::tempdir().unwrap();
        let context = context(temp.path());
        let admitted = managed_work::scope(Some(context.clone()), async {
            AdmittedProducer::begin("autoflow_tick").unwrap()
        })
        .await;
        let entered = Arc::new(AtomicBool::new(false));
        let work_entered = entered.clone();
        let task = tokio::spawn(admitted.run(async move {
            work_entered.store(true, Ordering::SeqCst);
            std::future::pending::<anyhow::Result<()>>().await
        }));
        while !entered.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 1);
    }
}
