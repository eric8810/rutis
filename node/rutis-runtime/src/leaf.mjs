// Leaf plugins, as the SDK (@arcships/rutis) makes them: a JavaScript or
// TypeScript plugin that needs no Cordis. The runtime loads it into its
// Cordis Context like any plugin, so it shares services — and the logical
// event bus (./cordis-events.mjs) — with Cordis plugins in the same
// process; the plugin itself only sees `ctx.use`, `ctx.get`, `ctx.provide`,
// `ctx.effect`, `ctx.signal`, `ctx.on` and the five ways to emit (`emit`,
// `parallel`, `serial`, `waterfall`, `bail`), with `ctx.filter`.
// The runtime does not import the SDK: it recognises its plugins by the
// symbol the SDK marks them with.
import { KEEP, LEAF_FIBERS, LEAF_NAME } from './cordis-events.mjs'
import { refuseReserved } from './events.mjs'
import { UNDECLARED, notDeclared, notDeclaredOptional, unavailable } from './errors.mjs'
import { say } from './output.mjs'

const MAX_TIMER_MS = 2_147_483_647

const formatTimerValue = value => typeof value === 'number' ? String(value) : typeof value === 'string' ? JSON.stringify(value) : String(value)

function checkTimeoutDelay(delay) {
  if (typeof delay !== 'number' || !Number.isFinite(delay) || delay < 0) {
    throw new RangeError(`timeout delay must be a non-negative finite number of milliseconds, got ${formatTimerValue(delay)}`)
  }
  if (delay > MAX_TIMER_MS) {
    throw new RangeError(`timeout delay must be at most ${MAX_TIMER_MS} ms, got ${delay}`)
  }
}

function checkIntervalPeriod(period) {
  if (typeof period !== 'number' || !Number.isFinite(period) || period <= 0) {
    throw new RangeError(`interval period must be a positive finite number of milliseconds, got ${formatTimerValue(period)}`)
  }
  if (period > MAX_TIMER_MS) {
    throw new RangeError(`interval period must be at most ${MAX_TIMER_MS} ms, got ${period}`)
  }
}

function timerErrorText(error) {
  if (error instanceof Error || (error && typeof error === 'object' && typeof error.message === 'string')) {
    return `${error.name || 'Error'}: ${error.message}`
  }
  return String(error)
}

// Optional per-row unload cleanup budget: RUTIS_ROW_UNLOAD_TIMEOUT seconds
// (positive finite number, matching RUTIS_SHUTDOWN_TIMEOUT), unset (unlimited)
// by default so Cordis / existing unload semantics do not change unless opted in.
export function rowUnloadDeadline(env = process.env) {
  const seconds = Number(env?.RUTIS_ROW_UNLOAD_TIMEOUT)
  return Number.isFinite(seconds) && seconds > 0 ? seconds * 1000 : null
}

export function normalizeTimeoutMs(ms) {
  return typeof ms === 'number' && Number.isFinite(ms) && ms > 0 ? ms : null
}

export function formatTimeoutSeconds(ms) {
  return String(Number((ms / 1000).toPrecision(12)))
}

// The stuck cleanup keeps running in the background (JavaScript cannot stop
// it); the row is unloaded all the same, and reloading it here runs the new
// generation beside that remnant. That risk is the plugin's to take (plugins
// are trusted, not sandboxed): the runtime says what happened and no more.
export function rowUnloadTimeoutText({ runtime = 'node', target, budgetMs, native = false }) {
  const seconds = formatTimeoutSeconds(budgetMs)
  const action = native
    ? 'stopped waiting and finished unloading the row'
    : 'skipped remaining cleanups and withdrew its services'
  return `runtime ${runtime}: cleanup of ${target} did not finish within ${seconds} s; ${action} (the stuck cleanup may still be running; fix it, or isolate this row in its own runtime)`
}

function resolveUnloadOptions(unloadOptions, context, spec) {
  if (typeof unloadOptions === 'function') {
    const resolved = unloadOptions(context) ?? {}
    return {
      budgetMs: normalizeTimeoutMs(resolved.budgetMs),
      runtime: resolved.runtime ?? 'node',
      target: resolved.target ?? `plugin ${spec.name ?? 'leaf'}`,
      report: resolved.report ?? (line => say(`${line}\n`)),
    }
  }
  const hasExplicit = unloadOptions !== null && typeof unloadOptions === 'object' && 'rowUnloadTimeout' in unloadOptions
  return {
    budgetMs: hasExplicit ? normalizeTimeoutMs(unloadOptions.rowUnloadTimeout) : rowUnloadDeadline(),
    runtime: unloadOptions?.runtimeName ?? 'node',
    target: unloadOptions?.rowName ? `row ${unloadOptions.rowName}` : `plugin ${spec.name ?? 'leaf'}`,
    report: unloadOptions?.report ?? (line => say(`${line}\n`)),
  }
}

// The plugin API this runtime runs: a plugin written against a newer one
// is refused, naming both. 3: the unified events of rutis 0.13 (#464).
export const PLUGIN_API = 3

const PLUGIN = Symbol.for('rutis.leaf-plugin')

export const isLeaf = value => value?.[PLUGIN] === true

// A filter predicate answers at once (§6): a Promise or thenable would be
// truthy and keep the listener, so it fails the dispatch instead (#637).
const filterAnswer = predicate => descriptor => {
  const answer = predicate(descriptor)
  if (answer !== null && (typeof answer === 'object' || typeof answer === 'function') && typeof answer.then === 'function') {
    Promise.resolve(answer).then(() => {}, () => {})
    throw new TypeError('a filter predicate must answer with a boolean, not a Promise')
  }
  return answer
}

// Refuse a plugin that needs a newer plugin API than this runtime's.
export function supported(plugin, name) {
  if (plugin.api > PLUGIN_API) {
    throw new Error(`plugin ${name} needs plugin API ${plugin.api}; this runtime supports ${PLUGIN_API}: upgrade @arcships/rutis-runtime where the host runs`)
  }
  return plugin
}

// Cordis's internal/* events drive the runner itself and do not exist on the
// other runtimes, so a leaf plugin can neither listen to nor emit them
// (internal/* stays in each runtime, design §7). This is the one place the
// Node side defines the check: the leaf adapter and the test tool use the
// wording here (`node/rutis/src/testing.mjs` repeats it, since the SDK is
// its own package and cannot import the runtime). A name is a string:
// Cordis's `emit` takes an object, null or function first argument as
// `this`, so any other type would let `emit(null, 'internal/service')` past
// the check.
export const INTERNAL_MESSAGE = name => `event ${name} is internal to the runtime`

export function reserved(name) {
  if (typeof name !== 'string') throw new TypeError(`an event name is a string, not ${name === null ? 'null' : typeof name}`)
  if (name.startsWith('internal/')) throw new Error(INTERNAL_MESSAGE(name))
  return name
}

// A name a leaf plugin emits: not internal/*, and not rutis/*
// (ReservedEvent, refused synchronously by every emitting method).
function emittable(name) {
  reserved(name)
  refuseReserved(name)
  return name
}

// What a leaf plugin using a service that neither its `inject` nor its
// row's declares, and that it does not provide itself, is told whether or
// not the service is there: not that it is missing, but what to declare
// (#676). The same in every runtime
// and testing tool (./errors.mjs).
export { UNDECLARED }

// What a leaf plugin providing a service someone else provides there is
// told: `forecast is already provided by a: rename one of them` (§8.1
// row 13, #937): the same sentence every provider gives.
export const ALREADY_PROVIDED = (name, provider) =>
  `${name} is already provided by ${provider === 'the host' ? 'the host: rename it' : `${provider}: rename one of them`}`

// Marks the test driver (./testing/rutis-test.mjs): it is the test, not a
// plugin under the rules, and uses whatever service the test names,
// declared or not, as Python's test tool reads the runtime's services.
// Not Symbol.for: no plugin outside this package can set it.
export const USES_ANY = Symbol('rutis.uses-any')

// The Cordis plugin that runs a leaf plugin. Events are the Context's:
// `context.on` owns listener cleanup through the plugin's fiber.
// `rowInject`: the names its row's own `inject` adds.
// `providerOf(context, name)`: who already provides `name` there (a row's
// name, or `the host`), to say so when the plugin provides it too.
export function toCordis(spec, rowInject = [], providerOf, unloadOptions) {
  // What the plugin may `use`: its `inject` and its row's `inject` (as
  // Rust's `require` reads only the injects); the test driver, anything.
  // It may `get` its `optional` too.
  const usesAny = spec[USES_ANY] === true
  const uses = name => usesAny || (spec.inject ?? []).includes(name) || rowInject.includes(name)
  return {
    name: spec.name ?? 'leaf',
    inject: spec.inject,
    async apply(context, config) {
      LEAF_FIBERS.add(context.fiber)
      // What it provides itself is declared too, while it provides it: a
      // plugin reads what it provides (as in every other runtime). Kept
      // here, each entry until the function its provide returned is called:
      // Cordis's get does not see what a loading fiber provides, and its
      // fiber store drops a withdrawn name only some microtasks later, after
      // the plugin may have provided it again. (`context[name]` is no way
      // either: Cordis answers names such as `fiber`, `then` or `_u` itself.)
      const provided = new Map()
      const mayUse = name => uses(name) || provided.has(name)
      const mayGet = name => mayUse(name) || (spec.optional ?? []).includes(name)
      const read = name => provided.has(name) ? provided.get(name).value : context.get(name)
      // The unload stack: cleanups and the withdrawals of what it provides,
      // in the order they were registered, run in reverse when the plugin
      // goes (as Rust's effects: a withdrawal is an effect too). Cordis's own
      // `_unload` starts every disposal at once (`Promise.all`), so the one
      // Cordis effect below drains this stack instead: one entry at a time,
      // latest first, which is the order every other runtime gives.
      const steps = []
      let draining = false
      const drain = async () => {
        draining = true
        const ordered = steps.splice(0).reverse()
        const { budgetMs, runtime, target, report } = resolveUnloadOptions(unloadOptions, context, spec)
        // Default (unset): run every step without a deadline, preserving
        // Cordis / existing unload semantics.
        if (budgetMs === null) {
          // One at a time, latest first; a failing step goes where Cordis sends
          // a failing disposal (its logger), and the rest still run.
          for (const step of ordered) {
            try { await step.run() } catch (error) { context.logger.error(error) }
          }
          return
        }
        // Opt-in single-row budget: caps user cleanups only; framework
        // withdrawals always run even after a timeout (D8 invariant).
        const endAt = performance.now() + budgetMs
        let timedOut = false
        const TIMED_OUT = Symbol('row-unload-timeout')
        const reportTimeout = () => {
          timedOut = true
          report(rowUnloadTimeoutText({ runtime, target, budgetMs, native: false }))
        }
        for (const step of ordered) {
          if (step.withdrawal) {
            try { await step.run() } catch (error) { context.logger.error(error) }
            continue
          }
          if (timedOut) continue
          const remaining = Math.max(0, endAt - performance.now())
          if (remaining === 0) {
            reportTimeout()
            continue
          }
          let pending
          try {
            pending = Promise.resolve(step.run())
          } catch (error) {
            context.logger.error(error)
            continue
          }
          // Prevent unhandled rejections if a timed-out cleanup rejects later.
          pending.then(() => {}, () => {})
          let timer
          const winner = await Promise.race([
            pending.then(
              () => ({ ok: true }),
              error => ({ ok: false, error }),
            ),
            new Promise(resolve => {
              timer = setTimeout(() => resolve(TIMED_OUT), remaining)
              timer?.unref?.()
            }),
          ])
          clearTimeout(timer)
          if (winner === TIMED_OUT) {
            reportTimeout()
            continue
          }
          if (!winner.ok) context.logger.error(winner.error)
        }
      }
      // Registered first, drained last: an effect of the fiber, run among the
      // disposals Cordis starts together.
      context.effect(() => drain)
      const pluginName = spec.name ?? 'leaf'
      const isActive = () => {
        if (draining) return false
        try { return !context.signal?.aborted } catch { return true }
      }
      const removeStep = step => {
        const index = steps.indexOf(step)
        if (index >= 0) steps.splice(index, 1)
      }
      const reportTimerError = error => {
        say(`rutis: timer of plugin ${pluginName} failed: ${timerErrorText(error)}\n`)
      }
      const ctx = {
        use(name) {
          // One neither the plugin nor its row injects (an optional one is
          // read with `get`): say what to declare, not that it is missing
          // (#676), whether or not another row here happens to provide it.
          if (!mayUse(name)) throw notDeclared(name)
          const value = read(name)
          if (value === undefined) throw unavailable(name)
          return value
        },
        // An optional service: the service when there, else undefined.
        get(name) {
          if (!mayGet(name)) throw notDeclaredOptional(name)
          return read(name)
        },
        provide: (name, value) => {
          // Refuse late provide from an unloading or timed-out cleanup before
          // touching Cordis's store or this plugin's map (NoCrossGenCorruption).
          if (draining) throw new Error(`plugin ${spec.name ?? 'leaf'} is not active`)
          let withdraw
          try {
            withdraw = context.provide(name, value)
          } catch (error) {
            // Cordis's words name its internal fibers (`<root>`): say who.
            if (providerOf && /^service ".*" has been registered at <.*>$/.test(error?.message)) throw new Error(ALREADY_PROVIDED(name, providerOf(context, name)))
            throw error
          }
          const entry = { value }
          provided.set(name, entry)
          // Whichever comes first, the returned function or the registration's
          // own entry on the unload stack, withdraws it; the other finds it
          // gone (or the name provided again, which it leaves alone).
          const remove = async () => {
            // Only this provide's entry: the name may be provided again.
            if (provided.get(name) !== entry) return
            provided.delete(name)
            await withdraw()
          }
          // The withdrawal is an entry of the unload stack, as a cleanup is:
          // one registered after this provide runs before it and still reads
          // the service; one registered before runs after it and does not.
          steps.push({ run: remove, withdrawal: true })
          return () => remove()
        },
        effect: cleanup => {
          // As Rust's InactiveEffect: once the stack is being drained, what
          // is registered now would never run.
          if (draining) {
            process.stderr.write(`rutis: plugin ${pluginName} is not active: cleanup is not registered\n`)
            return
          }
          steps.push({ run: cleanup, withdrawal: false })
        },
        // Managed timers built on `effect` (#1325): leaf-only so native
        // Cordis plugins (and @cordisjs/plugin-timer) are never shadowed.
        timeout: (delayMs, callback) => {
          if (typeof callback !== 'function') throw new TypeError('timeout needs a callback function')
          checkTimeoutDelay(delayMs)
          if (!isActive()) {
            say(`rutis: plugin ${pluginName} is not active: timer is not registered\n`)
            return () => {}
          }
          let cancelled = false
          let invoking = false
          let handle
          let running
          const cleanup = () => {
            cancelled = true
            if (handle !== undefined) { clearTimeout(handle); handle = undefined }
            // Keep cleanup on `steps` while synchronously invoking `callback()`
            // or awaiting its Promise so a callback that self-cancels before
            // its first `await` is still awaited on unload before earlier LIFO
            // cleanups (such as closing a pool) run.
            if (!invoking && !running) removeStep(cleanup)
            return running
          }
          ctx.effect(cleanup)
          handle = setTimeout(() => {
            handle = undefined
            if (cancelled || !isActive()) { removeStep(cleanup); return }
            let result
            invoking = true
            try { result = callback() } catch (error) {
              invoking = false
              reportTimerError(error)
              removeStep(cleanup)
              return
            }
            if (result && typeof result.then === 'function') {
              running = Promise.resolve(result).then(() => {}, reportTimerError).finally(() => {
                running = undefined
                removeStep(cleanup)
              })
              invoking = false
            } else {
              invoking = false
              removeStep(cleanup)
            }
          }, delayMs)
          return () => { cleanup() }
        },
        interval: (periodMs, callback) => {
          if (typeof callback !== 'function') throw new TypeError('interval needs a callback function')
          checkIntervalPeriod(periodMs)
          if (!isActive()) {
            say(`rutis: plugin ${pluginName} is not active: timer is not registered\n`)
            return () => {}
          }
          let cancelled = false
          let invoking = false
          let handle
          let running
          const cleanup = () => {
            cancelled = true
            if (handle !== undefined) { clearTimeout(handle); handle = undefined }
            if (!invoking && !running) removeStep(cleanup)
            return running
          }
          const schedule = () => {
            if (cancelled || !isActive()) { removeStep(cleanup); return }
            handle = setTimeout(() => {
              handle = undefined
              if (cancelled || !isActive()) { removeStep(cleanup); return }
              let result
              invoking = true
              try { result = callback() } catch (error) {
                invoking = false
                reportTimerError(error)
                if (cancelled || !isActive()) removeStep(cleanup)
                else schedule()
                return
              }
              if (result && typeof result.then === 'function') {
                running = Promise.resolve(result).then(() => {}, reportTimerError).finally(() => {
                  running = undefined
                  if (cancelled || !isActive()) removeStep(cleanup)
                  else schedule()
                })
                invoking = false
              } else {
                invoking = false
                if (cancelled || !isActive()) removeStep(cleanup)
                else schedule()
              }
            }, periodMs)
          }
          ctx.effect(cleanup)
          schedule()
          return () => { cleanup() }
        },
        // The listener leaves with the plugin, or when the returned function
        // is called. `prepend` and `global` as Cordis's. Descriptors name the
        // plugin by its declared name, else by its row's id.
        on: (name, listener, options) => {
          const off = context.on(reserved(name), listener, { prepend: Boolean(options?.prepend), global: Boolean(options?.global), [LEAF_NAME]: spec.name ?? null })
          return () => { off() }
        },
        ...emitters(context, null),
        filter: predicate => {
          if (typeof predicate !== 'function') throw new TypeError('filter needs a predicate function')
          return emitters(context, { [KEEP]: filterAnswer(predicate) })
        },
        // Aborted when the row unloads, while its listeners are waited for.
        get signal() { return signalOf(context) },
      }
      // The config as the host checked it against the plugin's schema, its
      // defaults filled (the kernel's `rutis::config::check`, platform
      // cleanup §7.5): the runtime only passes it on.
      const cleanup = await spec.apply(ctx, config)
      if (cleanup !== undefined && cleanup !== null) {
        if (typeof cleanup !== 'function') throw new TypeError('apply must return a cleanup function or nothing')
        steps.push({ run: cleanup, withdrawal: false })
      }
    },
  }
}

// The five ways to emit, from `context`, with `thisArg` (a filter) when
// given. Every argument of `waterfall` is the event's: a terminal is given
// with `waterfall.with(terminal)(name, ...args)` (Cordis's own waterfall
// takes it as its last argument, which a leaf plugin, whose arguments may
// be functions, cannot tell apart).
function emitters(context, thisArg) {
  const args = (name, values) => thisArg ? [thisArg, emittable(name), ...values] : [emittable(name), ...values]
  const waterfall = terminal => (name, ...values) => context.waterfall(...args(name, values), terminal)
  return {
    emit: (name, ...values) => { context.emit(...args(name, values)) },
    parallel: (name, ...values) => context.parallel(...args(name, values)),
    serial: (name, ...values) => context.serial(...args(name, values)),
    waterfall: Object.assign(waterfall(undefined), { with: terminal => {
      if (typeof terminal !== 'function') throw new TypeError('waterfall.with needs a terminal function')
      return waterfall(terminal)
    } }),
    bail: (name, ...values) => context.bail(...args(name, values)),
  }
}

// The row's signal, from the runtime (`ctx.signal` of its Context); a
// Context without one (a Cordis application hosting the plugin) gets one
// aborted when the plugin's fiber goes.
const signals = new WeakMap()
function signalOf(context) {
  try {
    const signal = context.signal
    if (signal) return signal
  } catch {}
  const fiber = context.fiber
  let controller = signals.get(fiber)
  if (!controller) {
    signals.set(fiber, controller = new AbortController())
    context.effect(() => () => controller.abort())
  }
  return controller.signal
}
