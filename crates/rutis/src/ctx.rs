use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use crate::bus::EventBus;
use crate::diagnostics::{
    DependencyDiagnostics, DependencyStatus, PluginDiagnostics, ResolvedDependency,
    RuntimeDiagnostics, ServiceAccess,
};
use crate::effect::{Disposer, Effect, EffectRecord};
use crate::error::{
    default_sink, Error, ErrorKind, ErrorSink, ServiceReadError, ServiceReadFailure,
};
use crate::fiber::{
    join_task, mark_subtree_lineage, publish_subtree_closing, spawn_fiber, DisposeWaitError,
    FiberInner, FiberState, FiberView, Intent, PluginId, TransitionTask,
};
use crate::host::CtxHost;
use crate::instrument::InstrumentMode;
use crate::internal::CtxInternal;
use crate::key::{InstanceId, Key, ScopeId, TypeKey};
#[cfg(feature = "observability")]
use crate::observability::{
    outcome_of, Instrumentation, ObservabilitySnapshot, OperationId, Phase, SITE_SERVICE_LOOKUP,
};
use crate::plugin::{DynPlugin, PluginFactory};
use crate::registry::{Binding, Registry, StoredValue, ValueSlot};
use crate::writer::ServiceWriter;

pub(crate) struct Shared {
    /// `crate::sync`: a shuttle mutex in the shuttle models (#622 item 1).
    pub admission: crate::sync::Mutex<()>,
    pub handle: Handle,
    pub bus: EventBus,
    pub registry: Registry,
    pub error_sink: ErrorSink,
    pub next_plugin_id: AtomicU64,
    pub closing: AtomicBool,
    pub shutdown_task: Mutex<Option<Arc<TransitionTask>>>,
    /// How long a plugin waits for its services before the error sink is
    /// told which ones (`CtxHost::report_waiting_after`); `None`: never.
    pub waiting_report: Mutex<Option<std::time::Duration>>,
    /// What names keys in those reports (`CtxHost::name_keys_with`), held
    /// by whoever added them.
    pub key_namers: Mutex<Vec<std::sync::Weak<crate::host::KeyNamer>>>,
    /// Fixed for the life of this root; `Off` has no store.
    #[cfg(feature = "observability")]
    pub instrument: Instrumentation,
}

impl Shared {
    #[cfg(feature = "observability")]
    pub(crate) fn metrics(&self) -> Option<&crate::observability::Metrics> {
        self.instrument.metrics()
    }

    #[cfg(feature = "observability")]
    pub(crate) fn metrics_arc(&self) -> Option<Arc<crate::observability::Metrics>> {
        self.instrument.metrics_arc()
    }
}

pub(crate) struct CtxInner {
    pub(crate) shared: Arc<Shared>,
    pub(crate) parent: Option<Ctx>,
    pub(crate) fiber: Weak<FiberInner>,
    pub(crate) isolate: Option<(TypeKey, ScopeId)>,
    pub(crate) instance: InstanceId,
    pub(crate) plugin_id: PluginId,
    pub(crate) closing: Arc<AtomicBool>,
    /// The load generation that handed this context to plugin code. Root and
    /// framework-owned contexts have no generation; isolated contexts inherit it.
    pub(crate) generation: Option<u64>,
    pub(crate) generation_token: Option<CancellationToken>,
}

/// A plugin's context. Cloning is cheap; [`plugin`](Ctx::plugin) and
/// [`isolate`](crate::host::CtxHost::isolate) return new contexts that share
/// the same root.
#[derive(Clone)]
pub struct Ctx(Arc<CtxInner>);

struct AccessOutcome {
    found: Option<(PluginId, u64, bool)>,
    declared: bool,
    out_of_scope: bool,
    strict: bool,
    failure: Option<ServiceReadFailure>,
}

struct EffectFactoryLease(Arc<FiberInner>);

impl Drop for EffectFactoryLease {
    fn drop(&mut self) {
        self.0.finish_event();
    }
}

struct TimerExitSignal(tokio::sync::watch::Sender<bool>);

impl Drop for TimerExitSignal {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

async fn run_timer_once<F, Fut>(f: F) -> Result<(), Error>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(fut) => match crate::events::CatchUnwind::new(fut).await {
            Ok(result) => result,
            Err(panic) => Err(crate::error::panic_error(panic)),
        },
        Err(panic) => Err(crate::error::panic_error(panic)),
    }
}

async fn run_timer_mut<F, Fut>(f: &mut F) -> Result<(), Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(fut) => match crate::events::CatchUnwind::new(fut).await {
            Ok(result) => result,
            Err(panic) => Err(crate::error::panic_error(panic)),
        },
        Err(panic) => Err(crate::error::panic_error(panic)),
    }
}

fn report_timer_error(sink: &ErrorSink, owner: &str, error: Error) {
    let reported = Error::msg(format!("{owner}: timer failed: {error}")).shared();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(reported)));
}

impl Ctx {
    fn make_root(handle: Handle, sink: ErrorSink, mode: InstrumentMode) -> Ctx {
        #[cfg(not(feature = "observability"))]
        let _ = mode;
        let shared = Arc::new(Shared {
            admission: crate::sync::Mutex::new(()),
            handle,
            bus: EventBus::new(),
            registry: Registry::new(),
            error_sink: sink,
            next_plugin_id: AtomicU64::new(1),
            closing: AtomicBool::new(false),
            shutdown_task: Mutex::new(None),
            waiting_report: Mutex::new(Some(crate::fiber::waiting::DEFAULT_REPORT_AFTER)),
            key_namers: Mutex::new(Vec::new()),
            #[cfg(feature = "observability")]
            instrument: Instrumentation::new(mode),
        });
        let root_fiber = spawn_fiber(&shared, None, None, true);
        root_fiber.ctx.clone()
    }

    pub(crate) fn new_child(
        shared: Arc<Shared>,
        parent: &Ctx,
        fiber: Weak<FiberInner>,
        isolate: Option<(TypeKey, ScopeId)>,
        instance: InstanceId,
        plugin_id: PluginId,
        closing: Arc<AtomicBool>,
    ) -> Self {
        Self(Arc::new(CtxInner {
            shared,
            parent: Some(parent.clone()),
            fiber,
            isolate,
            instance,
            plugin_id,
            closing,
            generation: None,
            generation_token: None,
        }))
    }

    pub(crate) fn new_root(
        shared: Arc<Shared>,
        fiber: Weak<FiberInner>,
        instance: InstanceId,
        plugin_id: PluginId,
        closing: Arc<AtomicBool>,
    ) -> Self {
        Self(Arc::new(CtxInner {
            shared,
            parent: None,
            fiber,
            isolate: None,
            instance,
            plugin_id,
            closing,
            generation: None,
            generation_token: None,
        }))
    }

    pub(crate) fn weak_fiber(&self) -> Weak<FiberInner> {
        self.0.fiber.clone()
    }

    pub(crate) fn for_generation(&self, generation: u64) -> Self {
        self.for_generation_with_token(generation, self.cancellation_token())
    }

    fn for_generation_with_token(&self, generation: u64, token: CancellationToken) -> Self {
        Self(Arc::new(CtxInner {
            shared: self.0.shared.clone(),
            parent: self.0.parent.clone(),
            fiber: self.0.fiber.clone(),
            isolate: self.0.isolate.clone(),
            instance: self.0.instance,
            plugin_id: self.0.plugin_id,
            closing: self.0.closing.clone(),
            generation: Some(generation),
            generation_token: Some(token),
        }))
    }

    fn check_generation(&self, current: u64, state: FiberState) -> Result<(), Error> {
        if let Some(expected) = self.0.generation {
            if expected != current {
                return Err(ErrorKind::StaleGeneration { expected, current }.into());
            }
            if matches!(state, FiberState::Unloading | FiberState::Disposed) {
                return Err(ErrorKind::InactiveEffect.into());
            }
            if !matches!(state, FiberState::Loading | FiberState::Active) {
                return Err(ErrorKind::InactiveGeneration {
                    generation: expected,
                    state,
                }
                .into());
            }
        }
        Ok(())
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.0.shared
    }

    /// True only while a live ancestor fiber owns this identity.
    pub(crate) fn in_instance(&self, id: InstanceId) -> bool {
        let mut current = self.0.fiber.upgrade();
        while let Some(fiber) = current {
            if fiber.instance == id {
                return true;
            }
            current = fiber.parent_fiber.as_ref().and_then(Weak::upgrade);
        }
        false
    }

    pub(crate) fn check_instance(&self, key: &TypeKey) -> Result<(), Error> {
        if let Some(id) = key.instance_id() {
            if !self.in_instance(id) {
                return Err(ErrorKind::InstanceOutOfScope { instance: id }.into());
            }
        }
        Ok(())
    }

    pub(crate) fn subtree_closing(&self) -> bool {
        let mut current = Some(self.clone());
        while let Some(ctx) = current {
            if ctx.0.closing.load(Ordering::SeqCst) {
                return true;
            }
            current = ctx.0.parent.clone();
        }
        false
    }

    pub(crate) fn registration_open(&self) -> Result<(), Error> {
        if self.0.shared.closing.load(Ordering::SeqCst) || self.subtree_closing() {
            Err(ErrorKind::Closed.into())
        } else {
            Ok(())
        }
    }

    /// Common precedence for public service and instance-event operations:
    /// permanent closure, inactive fiber, then key/instance validation.
    /// Registration itself repeats the state check under the admission lock.
    pub(crate) fn registration_preflight(&self) -> Result<(), Error> {
        self.registration_open()?;
        let fiber = self.0.fiber.upgrade().ok_or(ErrorKind::InactiveEffect)?;
        let tr = fiber.transition.lock().unwrap();
        self.check_generation(tr.generation, tr.state)?;
        if matches!(tr.state, FiberState::Unloading | FiberState::Disposed) {
            return Err(ErrorKind::InactiveEffect.into());
        }
        Ok(())
    }

    /// Mark this context's fiber as running the code of the library loaded
    /// as `generation` ([`crate::service::set_generation`]).
    pub(crate) fn set_code_generation(&self, generation: u64) {
        if let Some(fiber) = self.0.fiber.upgrade() {
            fiber.code_generation.store(generation, Ordering::SeqCst);
        }
    }

    /// The generation of the library whose code runs in this context's
    /// fiber or its nearest marked ancestor.
    pub(crate) fn code_generation(&self) -> Option<u64> {
        let mut current = self.0.fiber.upgrade();
        while let Some(fiber) = current {
            match fiber.code_generation.load(Ordering::SeqCst) {
                0 => current = fiber.parent_fiber.as_ref().and_then(Weak::upgrade),
                generation => return Some(generation),
            }
        }
        None
    }

    /// The name of the plugin owning this context.
    pub(crate) fn plugin_name(&self) -> String {
        self.0
            .fiber
            .upgrade()
            .map(|fiber| fiber.name.clone())
            .unwrap_or_default()
    }

    /// How diagnostics name this context when it emits an event: its marked
    /// row name, `"the host"` for the root fiber, or its plugin name.
    pub(crate) fn emitter_label(&self) -> String {
        if let Some(row) = self.row() {
            return row;
        }
        match self.0.fiber.upgrade() {
            Some(fiber) if fiber.is_root => "the host".to_owned(),
            Some(fiber) if !fiber.name.is_empty() => fiber.name.clone(),
            _ => "the host".to_owned(),
        }
    }

    /// The scope for `key`: walks up the parent contexts and takes the nearest
    /// isolate of that key.
    pub(crate) fn scope_for(&self, key: &TypeKey) -> Option<ScopeId> {
        let mut current = Some(self.clone());
        while let Some(ctx) = current {
            if let Some((k, scope)) = &ctx.0.isolate {
                if k == key {
                    return Some(scope.clone());
                }
            }
            current = ctx.0.parent.clone();
        }
        None
    }

    /// Reads the service of type `T`, in the isolate scope found along the parent
    /// chain. A service whose provider is not active, or which is being removed,
    /// is hidden, except from the provider's own subtree (so its cleanup can
    /// still read it). It is also hidden when the reading fiber is itself
    /// unloading or disposed, as with an inactive context in Cordis; the
    /// provider's own subtree is again exempt.
    ///
    /// An optional read: it does not gate and creates no reload relation;
    /// diagnostics record it as an undeclared access. `T` may be a trait
    /// object. Services a plugin needs go in its `Deps`.
    pub fn get<T: ?Sized + Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.read_optional::<T>(TypeKey::of::<T>())
    }

    /// An optional read under `key`: no gate, no reload relation; while
    /// loading, recorded as an access.
    fn read_optional<T: ?Sized + Send + Sync + 'static>(&self, key: TypeKey) -> Option<Arc<T>> {
        let scope = self.scope_for(&key);
        let out_of_scope = !self.in_instance_key(&key);
        let (result, found) = if out_of_scope {
            (None, None)
        } else {
            let binding = self.0.shared.registry.lookup(&key, scope.as_ref());
            self.read_binding_as::<T>(binding.as_ref())
        };
        if let Some(fiber) = self.0.fiber.upgrade() {
            if fiber.state() == FiberState::Loading {
                self.record_access(
                    &fiber,
                    &key,
                    scope.as_ref(),
                    AccessOutcome {
                        found,
                        declared: fiber.declared_injects.contains(&key),
                        out_of_scope,
                        strict: false,
                        failure: None,
                    },
                );
            }
        }
        result
    }

    /// Register `value` under `key` until the plugin stops or the
    /// returned [`Disposer`] withdraws it.
    fn provide_binding<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: TypeKey,
        value: Arc<T>,
    ) -> Result<Disposer, Error> {
        self.provide_inner(key, value, false)
            .map(|(disposer, _)| disposer)
    }

    fn require_inner<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: TypeKey,
        location: &'static std::panic::Location<'static>,
        provision: Option<&crate::service::Provision>,
    ) -> Result<Arc<T>, ServiceReadError> {
        #[cfg(feature = "observability")]
        {
            let sample = self.shared().metrics().map(|metrics| {
                metrics.start(OperationId::ServiceCall, Phase::Lookup, SITE_SERVICE_LOOKUP)
            });
            let result = self.require_inner_impl(key, location, provision);
            if let Some(sample) = sample {
                sample.finish(outcome_of(result.is_ok()));
            }
            result
        }
        #[cfg(not(feature = "observability"))]
        self.require_inner_impl(key, location, provision)
    }

    fn require_inner_impl<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: TypeKey,
        location: &'static std::panic::Location<'static>,
        provision: Option<&crate::service::Provision>,
    ) -> Result<Arc<T>, ServiceReadError> {
        let scope = self.scope_for(&key);
        let caller = self.0.fiber.upgrade();
        let own_service = caller.as_ref().is_some_and(|fiber| {
            fiber
                .provided
                .lock()
                .unwrap()
                .iter()
                .any(|(provided_key, provided_scope)| {
                    provided_key == &key && provided_scope.as_ref() == scope.as_ref()
                })
        });
        let mut current = caller.clone();
        let mut declared_by_injects = false;
        while let Some(fiber) = current {
            if fiber.declared_injects.contains(&key)
                && fiber.ctx.scope_for(&key).as_ref() == scope.as_ref()
            {
                declared_by_injects = true;
                break;
            }
            current = fiber
                .parent_fiber
                .as_ref()
                .and_then(std::sync::Weak::upgrade);
        }
        let declared = own_service || declared_by_injects;
        let failure = if !self.in_instance_key(&key) {
            Some(ServiceReadFailure::OutOfScope)
        } else if !key.has_type::<T>() {
            Some(ServiceReadFailure::TypeMismatch)
        } else if caller.as_ref().is_none_or(|fiber| {
            matches!(fiber.state(), FiberState::Unloading | FiberState::Disposed)
        }) && !own_service
        {
            Some(ServiceReadFailure::Inactive)
        } else if !declared {
            Some(ServiceReadFailure::Undeclared)
        } else {
            None
        };
        if let Some(reason) = failure {
            if let Some(fiber) = caller.as_ref() {
                self.record_access(
                    fiber,
                    &key,
                    scope.as_ref(),
                    AccessOutcome {
                        found: None,
                        declared,
                        out_of_scope: reason == ServiceReadFailure::OutOfScope,
                        strict: true,
                        failure: Some(reason),
                    },
                );
            }
            return Err(self.read_error(key, reason, location));
        }

        let binding = self.0.shared.registry.lookup(&key, scope.as_ref());
        // A marked service's entry serves the binding it was provided as:
        // another one in the slot (provided again, by another build) is not
        // the value its code was chosen for.
        if let Some(provision) = provision {
            if !binding
                .as_ref()
                .is_some_and(|binding| provision.is(binding))
            {
                let reason = ServiceReadFailure::Unavailable(DependencyStatus::Missing);
                return Err(self.read_error(key, reason, location));
            }
        }
        // The cached status is read-only: this path never invokes user check().
        // Self-provided services retain the existing loading/cleanup exemption.
        if !own_service {
            let status = binding
                .as_ref()
                .map_or(DependencyStatus::Missing, |binding| {
                    Registry::binding_status(binding)
                });
            if status != DependencyStatus::Ready {
                let reason = ServiceReadFailure::Unavailable(status);
                if let Some(fiber) = caller.as_ref() {
                    self.record_access(
                        fiber,
                        &key,
                        scope.as_ref(),
                        AccessOutcome {
                            found: None,
                            declared,
                            out_of_scope: false,
                            strict: true,
                            failure: Some(reason),
                        },
                    );
                }
                return Err(self.read_error(key, reason, location));
            }
        }
        let (value, found) = self.read_binding_as::<T>(binding.as_ref());
        // During removal, a new provider may take the same slot before this
        // fiber's own provide record is cleared. Do not grant that replacement
        // the self-access exemption.
        if own_service && found.is_some_and(|(provider, _, _)| provider != self.0.plugin_id) {
            let reason = if caller.as_ref().is_none_or(|fiber| {
                matches!(fiber.state(), FiberState::Unloading | FiberState::Disposed)
            }) {
                Some(ServiceReadFailure::Inactive)
            } else if !declared_by_injects {
                Some(ServiceReadFailure::Undeclared)
            } else {
                let status = binding
                    .as_ref()
                    .map_or(DependencyStatus::Missing, |binding| {
                        Registry::binding_status(binding)
                    });
                (status != DependencyStatus::Ready)
                    .then_some(ServiceReadFailure::Unavailable(status))
            };
            if let Some(reason) = reason {
                if let Some(fiber) = caller.as_ref() {
                    self.record_access(
                        fiber,
                        &key,
                        scope.as_ref(),
                        AccessOutcome {
                            found: None,
                            declared: declared_by_injects,
                            out_of_scope: false,
                            strict: true,
                            failure: Some(reason),
                        },
                    );
                }
                return Err(self.read_error(key, reason, location));
            }
        }
        let reason = value.is_none().then(|| {
            if !own_service
                && caller.as_ref().is_none_or(|fiber| {
                    matches!(fiber.state(), FiberState::Unloading | FiberState::Disposed)
                })
            {
                return ServiceReadFailure::Inactive;
            }
            let status = binding
                .as_ref()
                .map_or(DependencyStatus::Missing, |binding| {
                    Registry::binding_status(binding)
                });
            // The binding may have changed state since the failed read.
            // Report the failed read, not a contradictory Ready.
            ServiceReadFailure::Unavailable(if status == DependencyStatus::Ready {
                DependencyStatus::Missing
            } else {
                status
            })
        });
        let result = match value {
            Some(value) => Ok(value),
            None => Err(self.read_error(key.clone(), reason.unwrap(), location)),
        };
        if let Some(fiber) = caller.as_ref() {
            self.record_access(
                fiber,
                &key,
                scope.as_ref(),
                AccessOutcome {
                    found,
                    declared,
                    out_of_scope: false,
                    strict: true,
                    failure: reason,
                },
            );
        }
        result
    }

    fn read_error(
        &self,
        key: TypeKey,
        reason: ServiceReadFailure,
        location: &'static std::panic::Location<'static>,
    ) -> ServiceReadError {
        ServiceReadError {
            key,
            plugin_id: self.0.plugin_id,
            instance: self.instance(),
            location,
            reason,
        }
    }

    fn read_binding_as<T: ?Sized + Send + Sync + 'static>(
        &self,
        binding: Option<&Arc<Binding>>,
    ) -> (Option<Arc<T>>, Option<(PluginId, u64, bool)>) {
        let Some(binding) = binding else {
            return (None, None);
        };
        let Some(provider) = binding.provider.upgrade() else {
            return (None, None);
        };
        let self_access = self.in_subtree_of(&provider);
        let found = Some((binding.provider_id, binding.provider_gen, !self_access));
        if !self_access {
            match self.0.fiber.upgrade() {
                None => return (None, found),
                Some(accessor)
                    if matches!(
                        accessor.state(),
                        FiberState::Unloading | FiberState::Disposed
                    ) =>
                {
                    return (None, found);
                }
                _ => {}
            }
            if provider.state() != FiberState::Active || binding.removing.load(Ordering::SeqCst) {
                return (None, found);
            }
        }
        (binding.value.snapshot().downcast::<T>(), found)
    }

    fn record_access(
        &self,
        fiber: &Arc<FiberInner>,
        key: &TypeKey,
        scope: Option<&ScopeId>,
        outcome: AccessOutcome,
    ) {
        let (provider, generation, external) = outcome
            .found
            .map(|(p, g, x)| (Some(p), Some(g), x))
            .unwrap_or((None, None, false));
        let access = ServiceAccess {
            key: key.clone(),
            scope: scope.map(|s| s.to_string()),
            provider,
            generation,
            declared: outcome.declared,
            external,
            out_of_scope: outcome.out_of_scope,
            strict: outcome.strict,
            failure: outcome.failure,
        };
        let mut accesses = fiber.accesses.lock().unwrap();
        if !accesses.contains(&access) {
            accesses.push(access);
        }
    }

    fn in_subtree_of(&self, other: &Arc<FiberInner>) -> bool {
        let mut current = self.0.fiber.upgrade();
        while let Some(fiber) = current {
            if Arc::ptr_eq(&fiber, other) {
                return true;
            }
            current = fiber.parent_fiber.as_ref().and_then(|w| w.upgrade());
        }
        false
    }

    /// Provides `value` under its own type until the plugin stops (or the
    /// returned [`Disposer`] withdraws it). A `#[rutis::service]` type is
    /// offered to other languages by its name too.
    pub fn provide<T: Send + Sync + 'static>(&self, value: T) -> Result<Disposer, Error> {
        self.provide_binding::<T>(TypeKey::of::<T>(), Arc::new(value))
    }

    /// Provides `value` under the type `T`, typically a trait object:
    /// `ctx.provide_as::<dyn Llm>(Arc::new(MyLlm))`.
    pub fn provide_as<T: ?Sized + Send + Sync + 'static>(
        &self,
        value: Arc<T>,
    ) -> Result<Disposer, Error> {
        self.provide_binding::<T>(TypeKey::of::<T>(), value)
    }

    /// Runs `f` now and registers the future it returns as a cleanup, run
    /// when the plugin stops (in reverse registration order). As Cordis's
    /// `ctx.effect`: when the plugin is already stopping, `f` does not run
    /// and the result is `InactiveEffect`, so nothing is acquired that
    /// would not be released.
    ///
    /// ```no_run
    /// # async fn demo(ctx: &rutis::Ctx) -> rutis::Result {
    /// ctx.effect(|| {
    ///     let stop = ctx.clone();
    ///     let task = tokio::spawn(async move { stop.cancelled().await });
    ///     async move {
    ///         let _ = task.await; // wait for it to exit at stop
    ///         Ok(())
    ///     }
    /// })?;
    /// # Ok(()) }
    /// ```
    ///
    /// Where it is called is kept: a shutdown that runs out of time names
    /// the cleanup by it (`the cleanup registered at src/lib.rs:12:9`).
    #[track_caller]
    pub fn effect<Fut>(&self, f: impl FnOnce() -> Fut) -> Result<Disposer, Error>
    where
        Fut: Future<Output = Result<(), Error>> + Send + 'static,
    {
        let origin = crate::effect::Origin::Effect(std::panic::Location::caller());
        let record = self.register_effect_named("anonymous".into(), origin, move || {
            let cleanup = f();
            Effect::AsyncDisposer(Box::new(move || Box::pin(cleanup)))
        })?;
        Ok(self.record_disposer(record))
    }

    /// Runs `f` once after `delay`, unless cancelled early via the returned
    /// [`Disposer`] or automatically when this plugin stops.
    ///
    /// Built on [`effect`](Ctx::effect): when the plugin is already stopping,
    /// no task is started and the result is `InactiveEffect` (or `Closed` on
    /// root shutdown). Errors and panics from `f` are caught and sent to the
    /// host's [`ErrorSink`] without crashing the runtime. Once the callback
    /// finishes, its cleanup record detaches from the fiber so repeated
    /// one-shot timers do not accumulate.
    #[track_caller]
    pub fn timeout<F, Fut>(&self, delay: Duration, f: F) -> Result<Disposer, Error>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), Error>> + Send + 'static,
    {
        let origin = crate::effect::Origin::Effect(std::panic::Location::caller());
        let cancel = self.cancellation_token().child_token();
        let (exited_tx, mut exited_rx) = tokio::sync::watch::channel(false);
        let cleanup_cancel = cancel.clone();
        let record = self.register_effect_named("timer".into(), origin, move || {
            Effect::AsyncDisposer(Box::new(move || {
                Box::pin(async move {
                    cleanup_cancel.cancel();
                    let _ = exited_rx.wait_for(|done| *done).await;
                    Ok(())
                })
            }))
        })?;
        let handle = self.handle().clone();
        let sink = self.error_sink();
        let owner = self.timer_owner();
        let weak_record = Arc::downgrade(&record);
        crate::sync::spawn(&handle, async move {
            let exit = TimerExitSignal(exited_tx);
            let mut callback = Some(f);
            let fired = tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                _ = tokio::time::sleep(delay) => !cancel.is_cancelled(),
            };
            if fired {
                if let Some(run) = callback.take() {
                    let outcome = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        res = run_timer_once(run) => Some(res),
                    };
                    if let Some(Err(error)) = outcome {
                        report_timer_error(&sink, &owner, error);
                    }
                }
            }
            cancel.cancel();
            drop(callback);
            drop(exit);
            if let Some(record) = weak_record.upgrade() {
                // Claim and finish directly: the timer task has already exited
                // and signalled `exit`, so detach from `fiber.effects` and
                // `fiber.effect_index` immediately without spawning a redundant
                // cleanup task.
                if let Some(cleanups) = record.claim() {
                    drop(cleanups);
                    record.finish(None);
                }
            }
        });
        Ok(self.record_disposer(record))
    }

    /// Runs `f` repeatedly, waiting `period` after each run finishes before
    /// starting the next (fixed-delay, non-overlapping), until cancelled via
    /// the returned [`Disposer`] or automatically when this plugin stops.
    ///
    /// Built on [`effect`](Ctx::effect): `Duration::ZERO` is rejected with
    /// `Validation`; registration on an unloading or disposed plugin returns
    /// `InactiveEffect` without starting a task. Errors and panics from `f`
    /// are caught and sent to the host's [`ErrorSink`], and the next tick
    /// still schedules after `period`.
    #[track_caller]
    pub fn interval<F, Fut>(&self, period: Duration, f: F) -> Result<Disposer, Error>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), Error>> + Send + 'static,
    {
        if period.is_zero() {
            return Err(ErrorKind::Validation {
                issues: vec!["interval period must be greater than zero".into()],
            }
            .into());
        }
        let origin = crate::effect::Origin::Effect(std::panic::Location::caller());
        let cancel = self.cancellation_token().child_token();
        let (exited_tx, mut exited_rx) = tokio::sync::watch::channel(false);
        let cleanup_cancel = cancel.clone();
        let record = self.register_effect_named("timer".into(), origin, move || {
            Effect::AsyncDisposer(Box::new(move || {
                Box::pin(async move {
                    cleanup_cancel.cancel();
                    let _ = exited_rx.wait_for(|done| *done).await;
                    Ok(())
                })
            }))
        })?;
        let handle = self.handle().clone();
        let sink = self.error_sink();
        let owner = self.timer_owner();
        let weak_record = Arc::downgrade(&record);
        crate::sync::spawn(&handle, async move {
            let exit = TimerExitSignal(exited_tx);
            let mut callback = f;
            loop {
                let due = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => false,
                    _ = tokio::time::sleep(period) => !cancel.is_cancelled(),
                };
                if !due {
                    break;
                }
                let outcome = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    res = run_timer_mut(&mut callback) => res,
                };
                if let Err(error) = outcome {
                    report_timer_error(&sink, &owner, error);
                }
            }
            cancel.cancel();
            drop(callback);
            drop(exit);
            if let Some(record) = weak_record.upgrade() {
                if let Some(cleanups) = record.claim() {
                    drop(cleanups);
                    record.finish(None);
                }
            }
        });
        Ok(self.record_disposer(record))
    }

    fn timer_owner(&self) -> String {
        match self.0.fiber.upgrade() {
            Some(fiber) if fiber.is_root => "the host".to_owned(),
            Some(fiber) => fiber.display_name(),
            None => "the host".to_owned(),
        }
    }

    fn provide_inner<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: TypeKey,
        value: Arc<T>,
        mutable: bool,
    ) -> Result<(Disposer, Arc<Binding>), Error> {
        self.registration_preflight()?;
        self.check_instance(&key)?;
        if !key.has_type::<T>() {
            return Err(ErrorKind::Validation {
                issues: vec![format!(
                    "service key {} expects value of type {}, got {}",
                    key.describe(),
                    key.type_name(),
                    std::any::type_name::<T>()
                )],
            }
            .into());
        }
        // A `#[rutis::service]` type is also served by name (R2), when it
        // is provided at the type itself (in an instance or not): a keyed
        // binding (`TypeKey::keyed`) is a second value of the type, which
        // would claim the same name, and a mutable binding is replaced by
        // its writer while the name would keep serving the first value.
        let marked = if mutable || key.name().is_some() {
            None
        } else {
            crate::service::marked::<T>(self)
        };
        let Some(entries) = marked else {
            let plain = !mutable && key.name().is_none();
            let provided = self.provide_native(key, value, mutable)?;
            // Said once it is provided: a refused provide serves nothing.
            if plain {
                if let Some(service) = crate::service::unserved::<T>(self) {
                    let note = Arc::new(ErrorKind::NotServedByName {
                        service: service.to_owned(),
                    });
                    let sink = self.error_sink();
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(note)));
                }
            }
            return Ok(provided);
        };
        // Both slots are checked before anything is registered: a provide
        // refused for either serves nothing, not even for a moment. The
        // name (R6) is checked by the exposer, where it would serve it.
        let scope = self.scope_for(&key);
        if self.slot_taken(&key) {
            let held = self
                .0
                .shared
                .registry
                .lookup(&key, scope.as_ref())
                .map(|binding| crate::registry::holder(&binding))
                .unwrap_or_else(|| "another plugin".to_owned());
            return Err(ErrorKind::ServiceExists(crate::service::taken_message(
                &self.key_name(&key),
                &held,
            ))
            .into());
        }
        let provision = Arc::new(crate::service::Provision::new());
        let exposure = |entries| crate::service::Exposure {
            ctx: self,
            native: &key,
            scope: scope.as_deref(),
            entries,
            provision: provision.clone(),
        };
        crate::service::admit(&exposure(entries.clone()))?;
        // Then the native service, then the name: a row the name wakes
        // finds what it calls. Registered after it, the name is withdrawn
        // before it when the provider unloads (cleanups run last in, first
        // out), as by the disposer below: no call by name finds the name
        // served and the native service gone.
        let (native, binding) = self.provide_native(key.clone(), value, mutable)?;
        provision.fill(&binding);
        match crate::service::expose(exposure(entries)) {
            None => Ok((native, binding)),
            // One disposer for both, the name going first.
            Some(Ok(exposed)) => Ok((crate::service::chain(exposed, native), binding)),
            Some(Err(error)) => {
                // Only a race with another provide of the name, or the
                // provider unloading meanwhile, gets here: the native
                // service goes with the refusal, on this root's runtime
                // whether or not the caller runs on one.
                self.handle().spawn(native.dispose());
                Err(error)
            }
        }
    }

    /// The name a message gives `key`: the first namer that names it (the
    /// loader's catalog, the rows' names), else its own description.
    pub(crate) fn key_name(&self, key: &TypeKey) -> String {
        let namers: Vec<_> = {
            let mut namers = self.0.shared.key_namers.lock().unwrap();
            namers.retain(|namer| namer.strong_count() > 0);
            namers.iter().filter_map(Weak::upgrade).collect()
        };
        namers
            .iter()
            .find_map(|namer| namer(key))
            .unwrap_or_else(|| key.describe())
    }

    /// Whether `key`'s slot, in the isolation scope this context gives it,
    /// holds a binding that is not being removed.
    pub(crate) fn slot_taken(&self, key: &TypeKey) -> bool {
        let scope = self.scope_for(key);
        self.0
            .shared
            .registry
            .lookup(key, scope.as_ref())
            .is_some_and(|existing| !existing.removing.load(Ordering::SeqCst))
    }

    fn provide_native<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: TypeKey,
        value: Arc<T>,
        mutable: bool,
    ) -> Result<(Disposer, Arc<Binding>), Error> {
        let scope = self.scope_for(&key);
        let event_key = key.clone();
        let event_scope = scope.clone();
        let shared = self.0.shared.clone();
        let named = self.key_name(&key);
        let label = format!("service provide: {}", key.describe());
        let inserted = Arc::new(Mutex::new(None));
        let inserted_slot = inserted.clone();
        let announced = Arc::new(Mutex::new(None));
        let announced_slot = announced.clone();
        let announced_binding = inserted.clone();
        let origin = crate::effect::Origin::Provide(key.clone());
        let ctx = self;
        let disposer = self.register_internal_effect_announced(
            label,
            origin,
            move |fiber, provider_gen, state| {
                // Admission and the fiber transition lock cover both the binding and
                // its cleanup record, so shutdown cannot miss a committed service.
                let binding = shared.registry.insert_binding(
                    key.clone(),
                    scope.clone(),
                    Binding {
                        value: if mutable {
                            ValueSlot::Mutable(Mutex::new(StoredValue::new(value)))
                        } else {
                            ValueSlot::Fixed(StoredValue::new(value))
                        },
                        provider: Arc::downgrade(fiber),
                        provider_id: fiber.id,
                        provider_gen,
                        removing: AtomicBool::new(false),
                    },
                    &named,
                )?;
                *inserted_slot.lock().unwrap() = Some(binding);
                fiber
                    .provided
                    .lock()
                    .unwrap()
                    .push((key.clone(), scope.clone()));
                let cleanup_shared = shared.clone();
                let provider = Arc::downgrade(fiber);
                let pid = fiber.id;
                let evict_scope = scope.clone();
                let evict_key = key.clone();
                if state == FiberState::Active {
                    shared.registry.notify_key_changed(&key);
                }
                Ok(Effect::AsyncDisposer(Box::new(move || {
                    let shared = cleanup_shared.clone();
                    let provider = provider.clone();
                    let scope = evict_scope.clone();
                    Box::pin(async move {
                        evict_and_finalize(&shared, provider, pid, provider_gen, evict_key, scope)
                            .await
                    })
                })))
            },
            move || {
                // The Provided announcement runs in the registration's
                // critical section (`Shared.admission`), after the binding and
                // its cleanup record are committed and before a withdrawal can
                // set `Unloading`. The same binding's Removed is emitted by
                // the cleanup, which only runs after that state change: the
                // events cannot arrive Removed before Provided (#622).
                let binding = announced_binding
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("the binding is inserted before the announcement");
                let event = ctx.service_changed(
                    &event_key,
                    event_scope.clone(),
                    &binding,
                    crate::ServiceChange::Provided,
                );
                if let Err(error) = ctx.emit(event) {
                    *announced_slot.lock().unwrap() = Some(error);
                }
            },
        )?;
        let binding = inserted
            .lock()
            .unwrap()
            .take()
            .expect("binding inserted before registration returns");
        if let Some(error) = announced.lock().unwrap().take() {
            self.error_sink()(error.shared());
        }
        Ok((disposer, binding))
    }

    fn service_changed(
        &self,
        key: &TypeKey,
        scope: Option<crate::key::ScopeId>,
        binding: &Binding,
        change: crate::ServiceChange,
    ) -> crate::ServiceChanged {
        crate::ServiceChanged {
            key: key.clone(),
            scope: scope.as_ref().map(|s| s.to_string()),
            provider: binding.provider_id,
            generation: binding.provider_gen,
            change,
            chain: self.scope(),
            row: self.row(),
        }
    }

    fn emit_service_changed(
        &self,
        key: &TypeKey,
        scope: Option<crate::key::ScopeId>,
        binding: &Binding,
        change: crate::ServiceChange,
    ) {
        let event = self.service_changed(key, scope, binding, change);
        if let Err(error) = self.emit(event) {
            self.error_sink()(error.shared());
        }
    }

    /// Framework-owned registration: admission, state check, insertion and
    /// cleanup ownership commit at one synchronous point. `f` must not call
    /// user code or try to acquire the admission lock again.
    pub(crate) fn register_internal_effect_named(
        &self,
        label: String,
        f: impl FnOnce(&Arc<FiberInner>, u64, FiberState) -> Result<Effect, Error>,
    ) -> Result<Disposer, Error> {
        self.register_internal_effect(label, crate::effect::Origin::Other, f)
    }

    /// [`register_internal_effect_named`](Self::register_internal_effect_named),
    /// saying where the cleanup comes from.
    pub(crate) fn register_internal_effect(
        &self,
        label: String,
        origin: crate::effect::Origin,
        f: impl FnOnce(&Arc<FiberInner>, u64, FiberState) -> Result<Effect, Error>,
    ) -> Result<Disposer, Error> {
        self.register_internal_effect_announced(label, origin, f, || {})
    }

    /// [`register_internal_effect`](Self::register_internal_effect) with a
    /// step run under the same admission, after the cleanup record is pushed
    /// and the transition lock is released: what a withdrawal of this
    /// registration must not precede. `announce` must not call user code or
    /// try to acquire the admission lock again.
    pub(crate) fn register_internal_effect_announced(
        &self,
        label: String,
        origin: crate::effect::Origin,
        f: impl FnOnce(&Arc<FiberInner>, u64, FiberState) -> Result<Effect, Error>,
        announce: impl FnOnce(),
    ) -> Result<Disposer, Error> {
        let _admission = self.0.shared.admission.lock().unwrap();
        self.registration_open()?;
        let fiber = self.0.fiber.upgrade().ok_or(ErrorKind::InactiveEffect)?;
        let tr = fiber.transition.lock().unwrap();
        self.check_generation(tr.generation, tr.state)?;
        if matches!(tr.state, FiberState::Unloading | FiberState::Disposed) {
            return Err(ErrorKind::InactiveEffect.into());
        }
        let effect = f(&fiber, tr.generation, tr.state)?;
        let record = EffectRecord::from(effect, label, origin, self.0.fiber.clone());
        fiber.push_effect(record.clone());
        drop(tr);
        announce();
        let handle = self.handle().clone();
        Ok(Disposer::new(Box::new(move || {
            let record = record.clone();
            let handle = handle.clone();
            Box::pin(async move { record.drain(&handle).await })
        })))
    }

    /// The mount admission a child's registration commits under (#622 item 1):
    /// the shuttle models split it from the spawn and drive the close
    /// against it.
    pub(crate) fn register_mount_effect(
        &self,
        child: &Arc<FiberInner>,
        make: impl FnOnce() -> Effect,
    ) -> Result<Arc<EffectRecord>, Error> {
        let _admission = self.0.shared.admission.lock().unwrap();
        self.registration_open()?;
        if child.closing.load(Ordering::SeqCst) || !child.alive.load(Ordering::SeqCst) {
            return Err(ErrorKind::Closed.into());
        }
        let parent = self.0.fiber.upgrade().ok_or(ErrorKind::InactiveEffect)?;
        let tr = parent.transition.lock().unwrap();
        self.check_generation(tr.generation, tr.state)?;
        if matches!(tr.state, FiberState::Unloading | FiberState::Disposed) {
            return Err(ErrorKind::InactiveEffect.into());
        }
        let record = EffectRecord::from(
            make(),
            format!("plugin mount: {} #{}", child.name, child.id.0),
            crate::effect::Origin::Mount,
            self.0.fiber.clone(),
        );
        parent.push_effect(record.clone());
        *child.mount.lock().unwrap() = Some(record.clone());
        Ok(record)
    }

    /// The disposer of a cleanup record: drains it early, once.
    pub(crate) fn record_disposer(&self, record: Arc<EffectRecord>) -> Disposer {
        let handle = self.handle().clone();
        Disposer::new(Box::new(move || {
            let record = record.clone();
            let handle = handle.clone();
            Box::pin(async move { record.drain(&handle).await })
        }))
    }

    /// Internal form of `effect`: returns the record itself, for callers that
    /// keep a reference to it (such as mount registration). The `Disposer`
    /// behaves as usual: dropping it does not run the cleanup, and the fiber's
    /// unload still runs it.
    pub(crate) fn register_effect_named(
        &self,
        label: String,
        origin: crate::effect::Origin,
        f: impl FnOnce() -> Effect,
    ) -> Result<Arc<EffectRecord>, Error> {
        let fiber = self.0.fiber.upgrade();
        if self.0.shared.closing.load(Ordering::SeqCst)
            || (fiber.is_none() && self.subtree_closing())
        {
            return Err(ErrorKind::Closed.into());
        }
        let fiber = fiber.ok_or(ErrorKind::InactiveEffect)?;
        let lease = {
            let _admission = self.0.shared.admission.lock().unwrap();
            let tr = fiber.transition.lock().unwrap();
            if self.0.shared.closing.load(Ordering::SeqCst)
                || (self.subtree_closing() && tr.state != FiberState::Loading)
            {
                return Err(ErrorKind::Closed.into());
            }
            self.check_generation(tr.generation, tr.state)?;
            if matches!(tr.state, FiberState::Unloading | FiberState::Disposed) {
                return Err(ErrorKind::InactiveEffect.into());
            }
            fiber.begin_event();
            EffectFactoryLease(fiber.clone())
        };
        // factory 锁外执行;但"状态检查 + effects 入队"必须在同一临界区
        //(transition → effects 嵌套,锁序无反向):否则检查通过后驱动恰好
        // 卸载取走 effects,新记录漏掉本轮清理而泄漏(评审 P1)
        let record = EffectRecord::from(f(), label, origin, self.0.fiber.clone());
        let handle = self.handle().clone();
        {
            let tr = fiber.transition.lock().unwrap();
            let stale = self.check_generation(tr.generation, tr.state).err();
            if stale.is_some() || matches!(tr.state, FiberState::Unloading | FiberState::Disposed) {
                drop(tr);
                // 生命周期已越过登记点:f() 可能已有副作用(如插入了监听器),
                // 立即排干该记录的清理并返失败
                let sink = self.error_sink();
                let drain_handle = handle.clone();
                crate::sync::spawn(&handle, async move {
                    if let Err(e) = record.drain(&drain_handle).await {
                        sink(e);
                    }
                    drop(lease);
                });
                return Err(stale.unwrap_or(ErrorKind::InactiveEffect.into()));
            }
            fiber.push_effect(record.clone());
        }
        drop(lease);
        Ok(record)
    }

    /// Mounts a plugin and returns its [`FiberView`](crate::host::FiberView). The
    /// child belongs to this context's fiber: its dispose is registered as an
    /// effect of the parent, so it unloads with the parent.
    pub fn plugin(&self, p: impl DynPlugin) -> FiberView {
        // A copy of a plugin definition is recorded as it mounts, so it ends
        // with the definition's origin even while it waits for dependencies.
        let copy = crate::definition::copy_of(&p);
        let fiber = spawn_fiber(&self.0.shared, Some(self), Some(Arc::new(p)), false);
        let view = self.mount_fiber(fiber);
        if let Some(definition) = copy {
            definition.mounted(&view);
        }
        view
    }

    /// Make this context's fiber an instance of `group`: a scope whose id is
    /// this fiber's [`InstanceId`](crate::host::InstanceId). The loader marks
    /// each group instance it creates; a host that builds its own instances
    /// with [`Ctx::plugin`] marks each one in that plugin's `apply`. Plugins
    /// mounted inside it, and the copies of plugin definitions mounted there
    /// with `Definition::at`, then see it in their scope chain
    /// ([`CtxHost::scope`](crate::host::CtxHost::scope)): the names shared
    /// per instance of `group` resolve to this instance.
    ///
    /// Marking it again with the same group is a no-op. It fails on the root
    /// (`config validation failed: ["the root is not a scope of a group"]`)
    /// and on a fiber already marked for another group (`config validation
    /// failed: ["this fiber is already a scope of group tenant, not
    /// session"]`).
    pub fn mark_scope(&self, group: &str) -> Result<(), Error> {
        let fiber = self.0.fiber.upgrade().ok_or(ErrorKind::InactiveEffect)?;
        if fiber.is_root {
            return Err(ErrorKind::Validation {
                issues: vec!["the root is not a scope of a group".into()],
            }
            .into());
        }
        let marked = fiber.scope_group.get_or_init(|| Arc::from(group));
        if &**marked != group {
            return Err(ErrorKind::Validation {
                issues: vec![format!(
                    "this fiber is already a scope of group {marked}, not {group}"
                )],
            }
            .into());
        }
        Ok(())
    }

    /// The marked fibers around this context, outermost first: each one's
    /// instance and group.
    fn scope_links(&self) -> Vec<(InstanceId, String)> {
        let mut chain = Vec::new();
        let mut current = self.0.fiber.upgrade();
        while let Some(fiber) = current {
            if let Some(group) = fiber.scope_group.get() {
                chain.push((fiber.instance, group.to_string()));
            }
            current = fiber.parent_fiber.as_ref().and_then(Weak::upgrade);
        }
        chain.reverse();
        chain
    }

    /// Record a plugin definition this context's generation made: false when
    /// the generation is already stopping (the definition ends at once).
    pub(crate) fn register_definition(&self, definition: Weak<crate::definition::Inner>) -> bool {
        let Some(fiber) = self.0.fiber.upgrade() else {
            return false;
        };
        let _admission = self.0.shared.admission.lock().unwrap();
        let tr = fiber.transition.lock().unwrap();
        if self.0.shared.closing.load(Ordering::SeqCst)
            || self.check_generation(tr.generation, tr.state).is_err()
            || matches!(tr.state, FiberState::Unloading | FiberState::Disposed)
        {
            return false;
        }
        fiber.definitions.lock().unwrap().push(definition);
        true
    }

    /// Finishes mounting: registers the cascading dispose and posts the first
    /// load. If the parent is no longer active, the child is disposed and never
    /// loads.
    fn mount_fiber(&self, fiber: std::sync::Arc<crate::fiber::FiberInner>) -> FiberView {
        let view = FiberView::from_inner(fiber.clone());
        if !fiber.alive.load(Ordering::SeqCst) {
            return view;
        }
        let child = view.clone();
        let sink = self.error_sink();
        let registered = self.register_mount_effect(&fiber, move || {
            Effect::AsyncDisposer(Box::new(move || {
                let child = child.clone();
                let sink = sink.clone();
                Box::pin(async move {
                    let closing_task = {
                        let _admission = child.inner.ctx.shared().admission.lock().unwrap();
                        child.inner.shutdown_inner.lock().unwrap().clone()
                    };
                    if let Some(task) = closing_task {
                        // Wait for the child's own cleanup, not its public
                        // shutdown result: the latter waits for this mount to
                        // detach and would form a parent/child cycle.
                        let _ = join_task(&task).await;
                        return Ok(());
                    }
                    // 级联 dispose:parent 卸载时子尚未处置,错误仅经 sink 可见;
                    // 子已 Disposed(调用方已从 dispose() 收到同一错误)则不再
                    // 重复上报——0.2.1 子终态退出也会 drain 本记录
                    let delivered = matches!(child.state().state, FiberState::Disposed);
                    if let Err(e) = child.dispose().await {
                        if !delivered {
                            sink(e);
                        }
                    }
                    Ok(())
                })
            }))
        });
        match registered {
            Ok(record) => {
                // Mount ownership was committed under the admission lock.
                drop(record);
                fiber.post(Intent::RefreshDeps);
            }
            Err(_) => {
                // parent 已失活:处置子 fiber,且不再触发装载(评审 #10:
                // 避免 Dispose 之后入队的重载意图无人处理)
                if fiber.closing.load(Ordering::SeqCst) {
                    // The subtree coordinator already owns the terminal intent.
                } else if self.0.shared.closing.load(Ordering::SeqCst) {
                    // Keep the orphan's terminal result available to its
                    // FiberView, even when root shutdown won the mount race.
                    drop(view.shutdown());
                } else {
                    fiber.post(Intent::Dispose);
                }
            }
        }
        view
    }

    /// Resolves when the current fiber generation is cancelled. Cancellation is
    /// cooperative: a plugin that never observes it can keep its unload, and so
    /// a `dispose`, waiting indefinitely.
    pub fn cancelled(&self) -> impl Future<Output = ()> + Send + 'static {
        let token = self.cancellation_token();
        async move { token.cancelled().await }
    }
}

impl crate::host::CtxHost for Ctx {
    fn instance(&self) -> InstanceId {
        self.0.instance
    }

    fn handle(&self) -> &Handle {
        &self.0.shared.handle
    }

    fn error_sink(&self) -> ErrorSink {
        self.0.shared.error_sink.clone()
    }

    fn root() -> Result<Ctx, Error> {
        let handle = Handle::try_current().map_err(|_| {
            ErrorKind::PluginFailed(
                "no tokio runtime in scope; construct inside #[tokio::test]/runtime, or use Ctx::root_with(handle)".into(),
            )
        })?;
        Ok(Self::root_with_sink(handle, default_sink()))
    }

    fn root_with(handle: Handle) -> Ctx {
        Self::root_with_sink(handle, default_sink())
    }

    fn root_with_sink(handle: Handle, sink: ErrorSink) -> Ctx {
        Self::make_root(handle, sink, InstrumentMode::Off)
    }

    #[cfg(feature = "observability")]
    fn root_with_instrument_mode(handle: Handle, mode: InstrumentMode) -> Ctx {
        Self::make_root(handle, default_sink(), mode)
    }

    #[cfg(feature = "observability")]
    fn root_with_sink_and_instrument_mode(
        handle: Handle,
        sink: ErrorSink,
        mode: InstrumentMode,
    ) -> Ctx {
        Self::make_root(handle, sink, mode)
    }

    #[cfg(feature = "observability")]
    fn instrument_mode(&self) -> InstrumentMode {
        self.0.shared.instrument.mode()
    }

    #[cfg(feature = "observability")]
    fn observability_snapshot(&self) -> ObservabilitySnapshot {
        self.0.shared.instrument.snapshot()
    }

    fn root_view(&self) -> Option<FiberView> {
        let mut current = self.clone();
        while let Some(parent) = current.0.parent.clone() {
            current = parent;
        }
        current.0.fiber.upgrade().map(FiberView::from_inner)
    }

    fn root_ctx(&self) -> Ctx {
        let mut current = self.clone();
        while let Some(parent) = current.0.parent.clone() {
            current = parent;
        }
        current
    }

    fn view(&self, id: crate::PluginId) -> Option<FiberView> {
        let root = self.root_view()?;
        let mut pending = vec![root.inner];
        while let Some(fiber) = pending.pop() {
            if fiber.id == id {
                return Some(FiberView::from_inner(fiber));
            }
            pending.extend(
                fiber
                    .children
                    .lock()
                    .unwrap()
                    .iter()
                    .filter_map(Weak::upgrade),
            );
        }
        None
    }

    fn is_shutting_down(&self) -> bool {
        self.0.shared.closing.load(Ordering::SeqCst)
    }

    fn report_waiting_after(&self, after: Option<std::time::Duration>) {
        *self.0.shared.waiting_report.lock().unwrap() = after;
    }

    fn name_keys_with(&self, namer: &Arc<crate::host::KeyNamer>) {
        let mut namers = self.0.shared.key_namers.lock().unwrap();
        namers.retain(|namer| namer.strong_count() > 0);
        namers.push(Arc::downgrade(namer));
    }

    fn diagnostics(&self) -> RuntimeDiagnostics {
        let mut plugins = Vec::new();
        if let Some(root) = self.root_view() {
            let mut pending = vec![root.inner];
            while let Some(fiber) = pending.pop() {
                pending.extend(
                    fiber
                        .children
                        .lock()
                        .unwrap()
                        .iter()
                        .filter_map(Weak::upgrade),
                );
                let snapshot = fiber.state_snapshot();
                let injects = fiber
                    .declared_injects
                    .iter()
                    .map(|key| {
                        let scope = fiber.ctx.scope_for(key);
                        let status = if !fiber.ctx.in_instance_key(key) {
                            DependencyStatus::OutOfScope
                        } else {
                            self.0
                                .shared
                                .registry
                                .dependency_status(key, scope.as_ref())
                        };
                        DependencyDiagnostics {
                            key: key.clone(),
                            scope: scope.as_ref().map(|s| s.to_string()),
                            status,
                        }
                    })
                    .collect();
                let resolved_dependencies = fiber
                    .last_deps
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|deps| {
                        deps.iter()
                            .map(|(provider, generation, key, scope)| ResolvedDependency {
                                key: key.clone(),
                                scope: scope.as_ref().map(|s| s.to_string()),
                                provider: *provider,
                                generation: *generation,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                plugins.push(PluginDiagnostics {
                    id: fiber.id,
                    instance: fiber.instance,
                    parent: fiber
                        .parent_fiber
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .map(|p| p.id),
                    name: fiber.name.clone(),
                    row: fiber.row.get().map(ToString::to_string),
                    platform: fiber.platform,
                    state: snapshot.state,
                    generation: snapshot.generation,
                    error: snapshot.error,
                    injects,
                    resolved_dependencies,
                    accesses: fiber.accesses.lock().unwrap().clone(),
                });
            }
        }
        RuntimeDiagnostics {
            shutting_down: self.is_shutting_down(),
            plugins,
            bindings: self.0.shared.registry.bindings_snapshot(),
            event_backlogs: self.events().backlogs(),
            // Asked for names only when it is displayed.
            key_names: crate::diagnostics::KeyNames(crate::fiber::waiting::namers(&self.0.shared)),
        }
    }

    fn shutdown(&self) -> crate::BoxFuture<'static, Result<(), Arc<ErrorKind>>> {
        let _admission = self.0.shared.admission.lock().unwrap();
        let task = {
            let mut slot = self.0.shared.shutdown_task.lock().unwrap();
            if let Some(task) = slot.as_ref() {
                task.clone()
            } else {
                let task = TransitionTask::new();
                *slot = Some(task.clone());
                let root = self.root_view();
                let subtree = match &root {
                    Some(root) => {
                        // Root shutdown uses the same marker pass as a
                        // subtree shutdown (#1025): mark the whole tree
                        // before publishing `Shared.closing`, so
                        // `Entry::live` never sees an ancestor closed while
                        // its own marker is still clear.
                        mark_subtree_lineage(&root.inner)
                    }
                    None => Vec::new(),
                };
                self.0.shared.closing.store(true, Ordering::SeqCst);
                publish_subtree_closing(&subtree);
                match root {
                    Some(root) => {
                        root.inner.post(Intent::Shutdown(task.clone()));
                    }
                    None => task.complete(Some(Arc::new(ErrorKind::Closed))),
                }
                task
            }
        };
        Box::pin(async move { join_task(&task).await })
    }

    fn shutdown_with_timeout(
        &self,
        limit: Duration,
    ) -> crate::BoxFuture<'static, Result<(), DisposeWaitError>> {
        let root = self.root_view();
        let pending = self.shutdown();
        let Some(root) = root else {
            // No root view remains only after its driver has exited; the
            // cached shutdown result is already available without a deadline.
            return Box::pin(async move { pending.await.map_err(DisposeWaitError::Failed) });
        };
        Box::pin(async move {
            let started = Instant::now();
            match tokio::time::timeout(limit, pending).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(DisposeWaitError::Failed(error)),
                Err(_) => {
                    let snapshot = root.state();
                    Err(DisposeWaitError::TimedOut {
                        plugin_id: root.id,
                        generation: snapshot.generation,
                        state: snapshot.state,
                        elapsed: started.elapsed(),
                        stuck: crate::fiber::stuck_below(&root.inner),
                    })
                }
            }
        })
    }

    fn scope(&self) -> Vec<crate::Scope> {
        self.scope_links()
            .into_iter()
            .map(|(instance, group)| crate::Scope {
                id: instance.to_string(),
                group,
            })
            .collect()
    }

    fn row(&self) -> Option<String> {
        let mut current = self.0.fiber.upgrade();
        while let Some(fiber) = current {
            if let Some(row) = fiber.row.get() {
                return Some(row.to_string());
            }
            current = fiber.parent_fiber.as_ref().and_then(Weak::upgrade);
        }
        None
    }

    fn isolate_label(&self, key: &TypeKey) -> Option<String> {
        self.scope_for(key).map(|scope| scope.to_string())
    }

    fn isolate(&self, key: impl Into<TypeKey>, label: &str) -> Ctx {
        let isolated = Ctx::new_child(
            self.0.shared.clone(),
            self,
            self.0.fiber.clone(),
            Some((key.into(), Arc::from(label))),
            self.instance(),
            self.0.plugin_id,
            self.0.closing.clone(),
        );
        match self.0.generation {
            Some(generation) => {
                isolated.for_generation_with_token(generation, self.cancellation_token())
            }
            None => isolated,
        }
    }

    fn plugin_with<C: Send + Sync + 'static>(
        &self,
        factory: impl PluginFactory<C>,
        config: C,
    ) -> FiberView {
        let fiber =
            crate::fiber::spawn_factory_fiber(&self.0.shared, Some(self), factory, config, false);
        self.mount_fiber(fiber)
    }

    fn dispose_self(&self) -> Result<(), Error> {
        let fiber = self.0.fiber.upgrade().ok_or(ErrorKind::InactiveEffect)?;
        if fiber.is_root {
            return Err(ErrorKind::Validation {
                issues: vec!["the root disposes through shutdown".into()],
            }
            .into());
        }
        // Registration happens in the call; the join future is not needed.
        FiberView::from_inner(fiber).register_dispose(|tr| {
            let stale = self.0.generation.is_some_and(|g| g != tr.generation);
            // A restart cancels the generation's token before it unloads.
            if stale
                || self.cancellation_token().is_cancelled()
                || matches!(tr.state, FiberState::Unloading | FiberState::Disposed)
            {
                return Err(ErrorKind::InactiveEffect.into());
            }
            Ok(())
        })?;
        Ok(())
    }

    fn cancellation_token(&self) -> CancellationToken {
        if let Some(token) = &self.0.generation_token {
            return token.clone();
        }
        match self.0.fiber.upgrade() {
            Some(fiber) => fiber.current_token(),
            // fiber 已析构 ≡ 代已结束:返回预取消 token,cancelled() 不永等(评审 P2)
            None => {
                let token = CancellationToken::new();
                token.cancel();
                token
            }
        }
    }

    fn provide_at<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: Key<T>,
        value: Arc<T>,
    ) -> Result<Disposer, Error> {
        self.provide_binding::<T>(key.erase(), value)
    }

    fn get_at<T: ?Sized + Send + Sync + 'static>(&self, key: &Key<T>) -> Option<Arc<T>> {
        self.read_optional::<T>(key.erase())
    }

    #[track_caller]
    fn require<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Arc<T>, ServiceReadError> {
        self.require_inner(TypeKey::of::<T>(), std::panic::Location::caller(), None)
    }

    #[track_caller]
    fn require_at<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: &Key<T>,
    ) -> Result<Arc<T>, ServiceReadError> {
        self.require_inner(key.erase(), std::panic::Location::caller(), None)
    }

    fn subscriptions(&self) -> Vec<crate::bus::EventSubscription> {
        self.events().subscriptions()
    }

    fn set_event_mode_catalog(&self, catalog: crate::host::EventModeCatalog) -> Result<(), Error> {
        self.events().set_event_mode_catalog(catalog)
    }

    fn event_mode_catalog(&self) -> crate::host::EventModeCatalog {
        self.events().event_mode_catalog()
    }
}

impl crate::internal::CtxInternal for Ctx {
    fn in_instance_key(&self, key: &TypeKey) -> bool {
        key.instance_id().is_none_or(|id| self.in_instance(id))
    }

    fn events(&self) -> &EventBus {
        &self.0.shared.bus
    }

    fn scope_instances(&self) -> Vec<(InstanceId, String)> {
        self.scope_links()
    }

    fn mark_row(&self, key: &str) -> Result<(), Error> {
        let fiber = self.0.fiber.upgrade().ok_or(ErrorKind::InactiveEffect)?;
        let marked = fiber.row.get_or_init(|| Arc::from(key));
        if &**marked != key {
            return Err(ErrorKind::Validation {
                issues: vec![format!("this fiber is already the row {marked}, not {key}")],
            }
            .into());
        }
        Ok(())
    }

    #[track_caller]
    fn require_provided_as<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: impl Into<TypeKey>,
        provision: &crate::service::Provision,
    ) -> Result<Arc<T>, ServiceReadError> {
        self.require_inner(key.into(), std::panic::Location::caller(), Some(provision))
    }

    fn provide_mut_at<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: impl Into<TypeKey>,
        value: Arc<T>,
    ) -> Result<(Disposer, ServiceWriter<T>), Error> {
        let key = key.into();
        let scope = self.scope_for(&key);
        let (disposer, binding) = self.provide_inner(key.clone(), value, true)?;
        let writer = ServiceWriter::new(key, scope, binding, self.0.shared.clone());
        Ok((disposer, writer))
    }

    fn effect_raw(&self, f: impl FnOnce() -> Effect) -> Result<Disposer, Error> {
        self.effect_named("anonymous", f)
    }

    fn effect_named(
        &self,
        label: impl Into<String>,
        f: impl FnOnce() -> Effect,
    ) -> Result<Disposer, Error> {
        let record = self.register_effect_named(label.into(), crate::effect::Origin::Other, f)?;
        Ok(self.record_disposer(record))
    }

    fn named(&self, name: impl Into<Arc<str>>) -> crate::events::Filtered<'_> {
        crate::events::Filtered::named(self, name.into())
    }
}

/// Withdraws a service: (1) marks this binding as being removed, so strict
/// reads fail at once while the provider's cleanup can still read it;
/// (2) cancels its consumers and has each re-check its dependencies, joining
/// them (a consumer whose driver has exited completes at once, so the join
/// does not hang); (3) once they have drained, removes the binding and
/// reports the removal, only if the slot still holds this binding: a slot a
/// new provide took over in the meantime is left alone, as TypeScript's
/// dispose frees the slot at once; (4) removes the entry from the provider's
/// `provided` list, so repeated provide/dispose on a long-lived root does
/// not accumulate.
async fn evict_and_finalize(
    shared: &Arc<Shared>,
    provider: Weak<FiberInner>,
    pid: crate::PluginId,
    provider_gen: u64,
    key: TypeKey,
    scope: Option<crate::key::ScopeId>,
) -> Result<(), Error> {
    let old = shared
        .registry
        .lookup(&key, scope.as_ref())
        .filter(|b| b.provider_id == pid && b.provider_gen == provider_gen);
    if let Some(binding) = &old {
        shared
            .registry
            .mark_removing_if(&key, scope.as_ref(), binding);
    }
    let consumers: Vec<Arc<FiberInner>> = shared
        .registry
        .consumers_of(&key, (pid, provider_gen, key.clone(), scope.clone()));
    let mut tasks = Vec::new();
    for fiber in &consumers {
        if fiber.id == pid {
            continue;
        }
        fiber.pre_cancel();
        if fiber.closing.load(Ordering::SeqCst) {
            let task = {
                let _admission = shared.admission.lock().unwrap();
                fiber.shutdown_inner.lock().unwrap().clone()
            };
            if let Some(task) = task {
                tasks.push(task);
            }
            continue;
        }
        let task = TransitionTask::new();
        // post_join 返回 false 时任务已在 post 内即刻完成(评审 #3)
        fiber.post_join(task.clone(), Intent::RefreshDepsJoin);
        tasks.push(task);
    }
    // 其它注入该键的 fiber(Pending 者)也重查(不取消:可能是等值合并)
    shared.registry.notify_key_changed(&key);
    for task in tasks {
        let _ = join_task(&task).await;
    }
    // 清理期自访问结束,最终摘除(仅当槽位未被替换)
    if let Some(binding) = old {
        let removed = shared
            .registry
            .finalize_binding_if(key.clone(), scope.clone(), &binding);
        if removed {
            if let Some(fiber) = provider.upgrade() {
                fiber.ctx.emit_service_changed(
                    &key,
                    scope.clone(),
                    &binding,
                    crate::ServiceChange::Removed,
                );
            }
        }
    }
    // ④摘除 provider 的 provided 记账:仅移除本键本作用域的一条(同键
    // 新 provide 的条目保留;fiber 卸载整表清空后此处自然 no-op)
    if let Some(fiber) = provider.upgrade() {
        let mut provided = fiber.provided.lock().unwrap();
        if let Some(pos) = provided.iter().position(|(k, s)| *k == key && *s == scope) {
            provided.swap_remove(pos);
        }
        // 稀疏即收缩(0.2.5):长寿 root 的瞬态记账容量不随历史 provide 滞留
        //(常驻键使表永不为空,按浪费率收缩)。
        if provided.capacity() > 64 && provided.len() * 4 < provided.capacity() {
            provided.shrink_to_fit();
        }
    }
    Ok(())
}

#[cfg(test)]
mod lookup_decision_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ApplyProbe(Arc<AtomicUsize>);

    impl DynPlugin for ApplyProbe {
        fn name(&self) -> &str {
            "apply-probe"
        }

        fn apply<'a>(&'a self, _ctx: &'a Ctx) -> crate::BoxFuture<'a, Result<Effect, Error>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Effect::Done) })
        }
    }

    /// Outside a runtime, `Ctx::root()` reports that there is none and does
    /// not make one up: afterwards this thread still has no runtime.
    ///
    /// guarantee: core/D8
    #[test]
    fn root_without_a_runtime_is_an_explicit_error() {
        assert!(
            Handle::try_current().is_err(),
            "test runs outside a runtime"
        );
        let error = match Ctx::root() {
            Ok(_) => panic!("Ctx::root() outside a runtime must fail"),
            Err(error) => error,
        };
        assert!(
            matches!(&*error, ErrorKind::PluginFailed(_)),
            "unexpected error: {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("no tokio runtime"), "{message}");
        assert!(message.contains("Ctx::root_with"), "{message}");
        assert!(
            Handle::try_current().is_err(),
            "Ctx::root() must not enter or create a runtime"
        );
    }

    #[tokio::test]
    async fn child_created_before_root_closes_but_mounted_afterward_never_applies() {
        let ctx = Ctx::root().unwrap();
        let root_view = ctx.root_view().unwrap();
        let applies = Arc::new(AtomicUsize::new(0));
        // Split the public plugin path at its two admission points to force
        // the otherwise narrow spawn/mount race without timing sleeps.
        let fiber = spawn_fiber(
            ctx.shared(),
            Some(&ctx),
            Some(Arc::new(ApplyProbe(applies.clone()))),
            false,
        );
        let root_shutdown = ctx.shutdown();
        let child = ctx.mount_fiber(fiber);
        root_shutdown.await.unwrap();
        child.shutdown().await.unwrap();
        assert_eq!(applies.load(Ordering::SeqCst), 0);
        assert_eq!(child.state().state, FiberState::Disposed);
        assert!(child.inner.effects.lock().unwrap().is_empty());
        assert!(child.inner.driver.lock().unwrap().is_none());
        assert!(ctx.shared().registry.bindings_snapshot().is_empty());
        assert!(root_view.inner.children.lock().unwrap().is_empty());
    }

    /// A binding's `Provided` is announced in the registration's critical
    /// section (#622): an unload sets `Unloading` under the same admission
    /// before its cleanup can withdraw the binding, so the removal cannot be
    /// announced first. Announcing after the admission (the pre-fix order)
    /// fails this probe, and with it the shuttle model
    /// `shuttle_a_bindings_provided_is_announced_before_its_removed` shows the
    /// inverted order.
    #[tokio::test]
    async fn a_bindings_announcement_runs_under_its_registration_admission() {
        let ctx = Ctx::root().expect("runtime in scope");
        let shared = ctx.shared().clone();
        let held = Arc::new(AtomicBool::new(false));
        let probe = held.clone();
        ctx.register_internal_effect_announced(
            "announcement probe".into(),
            crate::effect::Origin::Other,
            |_, _, _| Ok(Effect::Done),
            move || {
                probe.store(shared.admission.try_lock().is_err(), Ordering::SeqCst);
            },
        )
        .unwrap();
        assert!(
            held.load(Ordering::SeqCst),
            "the announcement ran without the registration's admission, so a withdrawal could \
             announce Removed first"
        );
    }

    /// Design D3 (#1325): completed one-shot `ctx.timeout`s detach from
    /// `fiber.effects` and `fiber.effect_index` so long-lived plugins do not
    /// accumulate dead records; early manual `Disposer::dispose()` detaches
    /// immediately too.
    #[tokio::test]
    async fn completed_timeouts_detach_from_fiber_effects_and_stay_bounded() {
        let root = Ctx::root().unwrap();
        let fiber = root.weak_fiber().upgrade().unwrap();

        // 1. 200 sequential one-shot timeouts leave 0 lingering records.
        for _ in 0..200 {
            let done = Arc::new(tokio::sync::Notify::new());
            let n = done.clone();
            root.timeout(Duration::ZERO, move || async move {
                n.notify_one();
                Ok(())
            })
            .unwrap();
            tokio::time::timeout(Duration::from_secs(2), done.notified())
                .await
                .expect("sequential timeout should fire");
        }
        rutis_test_support::eventually_with(
            || {
                (fiber.effects.lock().unwrap().is_empty()
                    && fiber.effect_index.lock().unwrap().is_empty())
                .then_some(())
            },
            "sequential timeouts detach from fiber.effects",
            || {
                format!(
                    "effects={}, index={}",
                    fiber.effects.lock().unwrap().len(),
                    fiber.effect_index.lock().unwrap().len()
                )
            },
        )
        .await;
        assert!(
            fiber.effects.lock().unwrap().capacity() <= 64,
            "sequential timeouts should not grow effects capacity"
        );

        // 2. Concurrent burst of 200 timeouts grows and shrinks back cleanly.
        let remaining = Arc::new(AtomicUsize::new(200));
        let all_done = Arc::new(tokio::sync::Notify::new());
        for _ in 0..200 {
            let rem = remaining.clone();
            let notify = all_done.clone();
            root.timeout(Duration::from_millis(1), move || async move {
                if rem.fetch_sub(1, Ordering::SeqCst) == 1 {
                    notify.notify_one();
                }
                Ok(())
            })
            .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), all_done.notified())
            .await
            .expect("burst of 200 timeouts should fire");
        rutis_test_support::eventually_with(
            || {
                (fiber.effects.lock().unwrap().is_empty()
                    && fiber.effect_index.lock().unwrap().is_empty())
                .then_some(())
            },
            "concurrent burst of timeouts detaches completely",
            || {
                format!(
                    "effects={}, index={}",
                    fiber.effects.lock().unwrap().len(),
                    fiber.effect_index.lock().unwrap().len()
                )
            },
        )
        .await;
        assert!(
            fiber.effects.lock().unwrap().capacity() <= 64,
            "effects capacity should shrink back after burst, got {}",
            fiber.effects.lock().unwrap().capacity()
        );

        // 3. Early manual cancellation detaches immediately on dispose().await.
        let t_cancel = root
            .timeout(Duration::from_secs(60), || async { Ok(()) })
            .unwrap();
        let i_cancel = root
            .interval(Duration::from_secs(60), || async { Ok(()) })
            .unwrap();
        assert_eq!(fiber.effects.lock().unwrap().len(), 2);
        t_cancel.dispose().await.unwrap();
        i_cancel.dispose().await.unwrap();
        assert!(fiber.effects.lock().unwrap().is_empty());
        assert!(fiber.effect_index.lock().unwrap().is_empty());

        root.shutdown().await.unwrap();
    }
}
