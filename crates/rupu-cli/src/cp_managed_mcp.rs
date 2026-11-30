//! The embedded catalog's local call coordinator. Transport cancellation may
//! drop a call; bounded ownership destroys its future before marking only this
//! coordinator ended. Detached work retains its independent receipts.
use std::sync::Arc;

use rupu_mcp::{CallCx, CatalogSource, ToolDef, ToolResult, ToolSource};
use serde_json::Value;

pub(crate) struct ManagedCatalog {
    inner: Arc<dyn ToolSource>,
    context: Result<Option<rupu_runtime::managed_work::Context>, String>,
}
impl ManagedCatalog {
    // Only the audited builtin catalog can opt into this contract in production.
    pub(crate) fn new(inner: CatalogSource) -> Self {
        Self {
            inner: Arc::new(inner),
            context: rupu_runtime::managed_work::Context::current()
                .map_err(|error| error.to_string()),
        }
    }
}
#[async_trait::async_trait]
impl ToolSource for ManagedCatalog {
    fn supports_managed_admission(&self) -> bool {
        self.context.is_ok()
    }
    fn tools(&self) -> Vec<ToolDef> {
        self.inner.tools()
    }
    async fn call(&self, name: &str, args: Value, cx: &CallCx) -> Option<ToolResult> {
        if !self.inner.tools().iter().any(|tool| tool.name == name) {
            return None;
        }
        let context = match &self.context {
            Ok(context) => context.clone(),
            Err(error) => return Some(ToolResult::Error(format!("managed tool context: {error}"))),
        };
        match rupu_runtime::managed_work::scope(
            context,
            rupu_runtime::managed_operation::run_bounded(
                "mcp_call",
                self.inner.call(name, args, cx),
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(error) => Some(ToolResult::Error(format!("managed tool call: {error}"))),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rupu_runtime::managed_work::Context;
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    struct PendingTool {
        entered: Arc<AtomicBool>,
        inner_dropped: Arc<AtomicBool>,
        context: Context,
    }
    #[async_trait::async_trait]
    impl ToolSource for PendingTool {
        fn tools(&self) -> Vec<ToolDef> {
            vec![ToolDef {
                name: "test.pending".into(),
                description: String::new(),
                input_schema: serde_json::json!({"type":"object"}),
                hints: Default::default(),
            }]
        }
        async fn call(&self, _: &str, _: Value, _: &CallCx) -> Option<ToolResult> {
            let context = Context::current().unwrap().unwrap();
            let mut child = context
                .begin("command_process", "independent_child")
                .unwrap();
            child.set_running(Some(std::process::id())).unwrap();
            drop(child);
            struct ObserveDrop(Context, Arc<AtomicBool>);
            impl Drop for ObserveDrop {
                fn drop(&mut self) {
                    let still_pending = self
                        .0
                        .snapshot(10)
                        .unwrap()
                        .entries
                        .iter()
                        .any(|entry| entry.owner.kind == "mcp_call");
                    self.1.store(still_pending, Ordering::SeqCst);
                }
            }
            let _drop = ObserveDrop(self.context.clone(), self.inner_dropped.clone());
            self.entered.store(true, Ordering::SeqCst);
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn mcp_notification_abort_ends_only_coordinator_after_inner_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(tmp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let source = ManagedCatalog {
            inner: Arc::new(PendingTool {
                entered: entered.clone(),
                inner_dropped: dropped.clone(),
                context: context.clone(),
            }),
            context: Ok(Some(context.clone())),
        };
        let server = Arc::new(
            rupu_mcp::McpServer::new(vec![Arc::new(source)], &rupu_mcp::ToolFilter::parse(&[]))
                .unwrap(),
        );
        let running = server.clone();
        let request = tokio::spawn(async move {
            running
                .handle(
                    serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":"test.pending","arguments":{}}}),
                    Some("session"),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server
            .handle(
                serde_json::json!({"jsonrpc":"2.0", "method":"notifications/cancelled",
            "params":{"requestId":1}}),
                Some("session"),
            )
            .await;
        assert!(tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .unwrap()
            .unwrap()
            .is_none());
        assert!(dropped.load(Ordering::SeqCst));
        let snapshot = context.snapshot(10).unwrap();
        assert_eq!(snapshot.total_unresolved, 1);
        assert_eq!(snapshot.entries[0].owner.kind, "command_process");
        assert_eq!(snapshot.terminal_count, 1);
    }
}
