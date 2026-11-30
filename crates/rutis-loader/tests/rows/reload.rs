//! All-or-nothing reload.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::common::*;
use rutis::host::{BoxFuture, CtxHost, FiberState};
use rutis_loader::report::EntryStatus;
use rutis_loader::resolve::Resolved;
use rutis_loader::{Builtins, Layer, LoaderError, LoaderOptions, Resolver};
use serde_json::json;

/// Each resolve of `mod` serves the next scripted version.
struct Versions {
    versions: Vec<Result<Arc<Resolved>, LoaderError>>,
    next: AtomicUsize,
}

impl Resolver for Versions {
    fn resolve<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Arc<Resolved>, LoaderError>> {
        Box::pin(async move {
            if name != "mod" {
                return Err(LoaderError::NotFound { name: name.into() });
            }
            let i = self
                .next
                .fetch_add(1, Ordering::SeqCst)
                .min(self.versions.len() - 1);
            self.versions[i].clone()
        })
    }
}

/// A fresh `Resolved` for the harness module `kind` (`echo` or `flaky`).
async fn module(h: &Harness, kind: &str) -> Arc<Resolved> {
    h.resolver().resolve(kind).await.unwrap()
}

/// guarantee: loader/reload-all-or-nothing
#[tokio::test]
async fn reload_is_all_or_nothing() {
    let h = Harness::new();
    let v1 = module(&h, "echo").await;
    let v_bad_apply = module(&h, "flaky").await;
    let v_good = {
        let mut b = Builtins::new();
        // Same factory name and injects as echo: an in-place swap.
        b.register_raw("mod", PlainEcho, None);
        b.resolve("mod").await.unwrap()
    };
    let resolver = Versions {
        versions: vec![
            Ok(v1.clone()),
            Err(LoaderError::Resolve {
                name: "mod".into(),
                message: "build broken".into(),
            }),
            Ok(v_bad_apply),
            Ok(v_good.clone()),
        ],
        next: AtomicUsize::new(0),
    };
    let (_root, loader) = mount_with_resolver(resolver).await;
    loader
        .reconcile(
            vec![Layer::new("rows", patches(json!([{ "insert": [{ "id": "m", "name": "mod", "config": { "label": "m" } }] }])))],
            None,
        )
        .await
        .unwrap();
    let plugin = loader.get("m").unwrap().plugin;
    assert_eq!(state(&loader, "m"), Some(FiberState::Active));

    // The new version does not resolve: the running one stays.
    let err = loader.reload("m").await.unwrap_err();
    assert!(matches!(err, LoaderError::Resolve { .. }), "{err:?}");
    assert_eq!(loader.get("m").unwrap().plugin, plugin);
    assert_eq!(state(&loader, "m"), Some(FiberState::Active));

    // It resolves but fails in apply: rolled back to the previous module.
    h.broken.store(true, Ordering::SeqCst);
    let err = loader.reload("m").await.unwrap_err();
    assert!(matches!(err, LoaderError::ApplyFailed { .. }), "{err:?}");
    assert_eq!(state(&loader, "m"), Some(FiberState::Active));
    h.broken.store(false, Ordering::SeqCst);

    // A good local version swaps in even with no time for remote unload.
    let report = loader
        .reload_with_timeout("m", Duration::ZERO)
        .await
        .unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(state(&loader, "m"), Some(FiberState::Active));
    assert!(matches!(
        loader.get("m").unwrap().status,
        EntryStatus::Running(_)
    ));
}

/// A plugin resolver panicking in a detached reload gives every caller a
/// terminal result. The next explicit reload can still take the row.
#[tokio::test]
async fn a_panicking_reload_is_reported_once_to_all_its_callers() {
    use tokio::sync::Notify;

    struct Panics {
        module: Arc<Resolved>,
        calls: Arc<AtomicUsize>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }
    impl Resolver for Panics {
        fn resolve<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Arc<Resolved>, LoaderError>> {
            Box::pin(async move {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if call == 1 || call == 2 {
                    self.entered.notify_one();
                    self.release.notified().await;
                    panic!("resolver failure");
                }
                Ok(self.module.clone())
            })
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (_root, loader) = mount_with_resolver(Panics {
        module: module(&Harness::new(), "echo").await,
        calls: calls.clone(),
        entered: entered.clone(),
        release: release.clone(),
    })
    .await;
    let rows =
        patches(json!([{ "insert": [{ "id": "m", "name": "mod", "config": { "label": "m" } }] }]));
    loader
        .reconcile(vec![Layer::new("rows", rows)], None)
        .await
        .unwrap();
    for bounded in [true, false] {
        let owner = tokio::spawn({
            let loader = loader.clone();
            async move {
                if bounded {
                    loader.reload_with_timeout("m", Duration::ZERO).await
                } else {
                    loader.reload("m").await
                }
            }
        });
        rutis_test_support::within("the resolver", entered.notified()).await;
        let mut waiter = Box::pin(loader.reload("m"));
        tokio::select! { biased;
            result = &mut waiter => panic!("the resolver is still waiting: {result:?}"),
            () = std::future::ready(()) => {},
        }
        release.notify_one();
        let (owner, waiter) =
            rutis_test_support::within("the panic reaching both callers", async {
                tokio::join!(owner, waiter)
            })
            .await;
        for result in [owner.unwrap(), waiter] {
            let error = result.unwrap_err();
            assert!(
                matches!(&error, LoaderError::RowOperationPanicked { id, message } if id == "m" && message.contains("resolver failure")),
                "{error}"
            );
        }
    }
    loader.reload("m").await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

struct PlainEcho;

impl rutis::host::PluginFactory<serde_json::Value> for PlainEcho {
    fn name(&self) -> &str {
        "echo"
    }

    fn build(
        &self,
        _config: &serde_json::Value,
    ) -> Result<Box<dyn rutis::host::DynPlugin>, rutis::Error> {
        Ok(Box::new(Quiet))
    }
}

struct Quiet;

impl rutis::host::DynPlugin for Quiet {
    fn name(&self) -> &str {
        "quiet"
    }

    fn apply<'a>(
        &'a self,
        _ctx: &'a rutis::Ctx,
    ) -> BoxFuture<'a, Result<rutis::host::Effect, rutis::Error>> {
        Box::pin(async { Ok(rutis::host::Effect::Done) })
    }
}

async fn mount_with_resolver(resolver: impl Resolver) -> (rutis::Ctx, rutis_loader::Loader) {
    let root = rutis::Ctx::root().unwrap();
    let plugin = rutis_loader::LoaderPlugin::new(resolver, LoaderOptions::default());
    let loader = plugin.handle();
    root.plugin(plugin).await.unwrap();
    (root, loader)
}
