// Test a plugin on a real host: give it the services it injects, call the
// services it provides, unload it.
//
//   const t = await load(plugin, { config: { city: 'Oslo' }, services: { llm } })
//   assert.equal(await t.service('weather').today(), 'sunny in Oslo')
//   assert.equal(await t.serial('weather/ask', 'Oslo'), 'sunny')
//   await t.unload()
//
// Several plugins on one `host()`:
//
//   const h = host({ services: { llm } })
//   const chat = await h.load(chatPlugin)
//   await h.parallel('session/created', id)
//
// The plugin runs in the real runtime (`@arcships/rutis-runtime`, or
// `@arcships/rutis-bun` under Bun) of a real host (`rutis-host test`:
// RUTIS_HOST, else the project's `@arcships/rutis-host`, else the one on
// PATH), started once per test process (platform cleanup
// §7.5): the host checks its config and fills its defaults, gates it on
// the services it injects, and dispatches its events; what crosses between
// it and the test crosses between processes. The test's listeners (`on`)
// and what it emits are those of a plugin next to it in the same runtime,
// the test tool's own; each of the test's services is a row of its own
// there. The plugin is loaded from its
// module, which must export it as default.

import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { PLUGIN_API, isPlugin } from './advanced.mjs'

export class PluginTestError extends Error {
  name = 'PluginTestError'
  /**
   * What went wrong, for a program to branch on: `not-running` (the row is
   * not up), `no-service` (it runs but has no such service), `timeout` (a
   * call did not return in time), or the code of the row's own error (a
   * config that does not match is `bad-config`).
   */
  code
  /** The details of `code`: `{row}`, `{row, service, services}`, `{service, method, limit}`, or the row error's own. */
  data
  constructor(message, { code, data } = {}) {
    super(message)
    this.code = code
    this.data = data
  }
}

const FILE = Symbol.for('rutis.plugin-file')

// Opt-in, low-noise lifecycle trace for the intermittent `testing-stuck`
// failure (#1394): host start/end, load applied/registered/refreshed, row
// unloads and test end, in order. It carries ids, never services' values.
const trace = process.env.RUTIS_TRACE
  ? (event, fields = {}) => console.error(`rutis test trace: ${JSON.stringify({ pid: process.pid, event, ...fields })}`)
  : () => {}
// A plugin definition a test double received (`@arcships/rutis/testing`):
// the runtime hands it over as this handle, and `load` hands it straight
// back, which mounts it in the runtime that made it
// (docs/design-test-tool-definition-load-2026-11-01.md). The marker only
// routes `load`; whether it is a real handle is the session's to know.
const RECEIVED = Symbol.for('rutis.plugin-definition')
const isReceived = value => value?.[RECEIVED] === true

// What the test serves the driver: its services' methods, by the
// service's name, and its listeners, by `listener:<id>`.
const served = new Map()
let nextListener = 0
function dispatch(target, method, args) {
  const object = served.get(target)
  if (object === undefined) throw new Error(`${target} is gone`)
  return target.startsWith('listener:') ? object(...args) : object[method](...args)
}

// `specifier` as the project in the current directory resolves it, as a
// file URL, if it does.
function fromProject(specifier) {
  try {
    return pathToFileURL(createRequire(join(process.cwd(), 'package.json')).resolve(specifier)).href
  } catch {
    return undefined
  }
}

// The host and runtime of this process, started at the first `load`.
let started
let harnessStop
/** End the test host now: the next load starts a host of its own. */
export function stopTestHost() {
  harnessStop?.()
  harnessStop = undefined
  started = undefined
}
function runtime() {
  // A test that timed out may leave a call the host cannot settle; when
  // the next test starts a host, end the stale one first so its session
  // does not keep `node --test` alive.
  if (started && out > 0) stopTestHost()
  started ??= starting()
  return started
}
function starting() {
  // The test that asks for the host may end before it is up (it timed out
  // while `load` was still starting it, #997): the start is given up then,
  // through `signal`, so the host stops and nothing keeps the process
  // running. That load stays unfinished, as a call that never returns does;
  // the next `load` starts a host of its own.
  const controller = new AbortController()
  let settled = false
  let givenUp = false
  const promise = (async () => {
    const bun = typeof globalThis.Bun !== 'undefined'
    const name = bun ? '@arcships/rutis-bun' : '@arcships/rutis-runtime'
    // The project's runtime (a dev dependency of the project, not of this
    // package), else one this package can import.
    let start
    try {
      ({ start } = await import(fromProject(`${name}/testing`) ?? `${name}/testing`))
    } catch (error) {
      if (error?.code !== 'ERR_MODULE_NOT_FOUND' && error?.code !== 'MODULE_NOT_FOUND' && !/Cannot find (module|package)/.test(error?.message)) throw error
      throw new PluginTestError(`the test tool runs plugins in ${name}: add it as a dev dependency`)
    }
    try {
      const harness = await start({ dispatch, outgoing: hold, signal: controller.signal })
      harnessStop = harness.stop
      harness.control.unref()
      held = harness.control
      trace('host-started')
      return harness.control
    } catch (error) {
      // Given up (the test that asked for the host ended): the load stays
      // unfinished, as a call that never returns does, and nothing is said
      // to a test that is over.
      if (givenUp) return new Promise(() => {})
      throw error
    }
  })()
  const settle = () => { settled = true }
  promise.then(settle, settle)
  testEnded?.(() => {
    if (settled) return
    trace('host-start-abandoned')
    givenUp = true
    controller.abort()
    if (started === promise) started = undefined
  })
  return promise
}

// `testEnded(fn)`: `fn` runs when the test running now ends, passed or
// failed (a timeout too): node:test's `after`, under `node --test`, or
// Bun's `onTestFinished`, under `bun test`. For the calls of a test
// (hold) and the hosts it makes (host). `ended` says whether the test
// running now has ended — `beforeEach` opens the next one — so that what a
// test left running when it ended keeps nothing of it alive (#997). What
// those hooks still do (unload a host, say) stays held meanwhile
// (`flushing`, under `node --test`): node:test cancels the tests after it
// when the event loop empties while an `after` hook is pending.
let ended = false
let flushing = false
let testEnded
if (typeof globalThis.Bun !== 'undefined') {
  const { onTestFinished, beforeEach } = await import('bun:test')
  beforeEach(() => { ended = false; pending = new Set() })
  // Outside a test (a file's top level, `beforeAll`), Bun has no test to
  // end: nothing runs.
  //
  // The hook takes `done` and always calls it (#994). Bun reads whether a
  // hook takes `done` from the function it wraps for the async context
  // running now (Bun issue #44552): a hook that takes nothing, registered
  // while an `AsyncLocalStorage` store is active — this tool's session
  // keeps one, and a test's own tracing may — is taken for a
  // done-callback hook. It runs, the runner waits for a `done` that never
  // comes, and the test fails at its timeout with "a beforeEach/afterEach
  // hook timed out". Declaring the parameter and calling it is what Bun
  // waits for either way.
  testEnded = fn => {
    try {
      onTestFinished(done => {
        ended = true
        const finish = typeof done === 'function' ? done : () => {}
        let result
        try { result = fn() } catch (error) { finish(error); return }
        if (result && typeof result.then === 'function') result.then(() => finish(), error => finish(error))
        else finish()
      })
    } catch {}
  }
} else if (process.env.NODE_TEST_CONTEXT || process.execArgv.includes('--test')) {
  const { after, beforeEach } = await import('node:test')
  beforeEach(() => { ended = false; pending = new Set() })
  testEnded = fn => after(async () => {
    ended = true
    flushing = true
    try { return await fn() } finally { flushing = false }
  })
}

// The driver, synchronously (the test waits) or not.
let control
// While an asynchronous call of this process is out (a service's method,
// a function or promise a plugin handed over), the session keeps the
// process running, until its reply comes or the test that made it ends
// (it failed at its timeout, say; testEnded): node:test reports and exits
// once nothing keeps the process running.
let held
let out = 0
// The releases of the calls the test running now made whose reply has not
// come: the test's end releases them too (host's hook, below), where the
// hook is certain to run. A call that went out just as the test's timeout
// ended it can have its own hook dropped by node:test, and then only this
// keeps the session — and with it `node --test` — from running to the
// tool's own call limit (#1457).
let pending = new Set()
function hold() {
  // The test that made this call is over (it failed at its timeout, say):
  // the call keeps nothing running, and its `after` hooks ran already, so
  // nothing would release it (#997).
  if (ended && !flushing) return () => {}
  let holding = true
  if (out++ === 0) held?.ref()
  const release = () => {
    if (!holding) return
    holding = false
    pending.delete(release)
    if (--out === 0) held?.unref()
  }
  // From inside the hooks that end the test (unload a host, say), the reply
  // releases it: a hook registered here would not run (the test is over),
  // and Bun should not take hooks from inside a hook.
  if (!ended) {
    pending.add(release)
    testEnded?.(release)
  }
  return release
}
// `target`: the driver itself (''), or a service by its name.
const NOT_STARTED = 'the host starts at the first load: load a plugin first'
function call(method, ...args) {
  if (!control) throw new PluginTestError(NOT_STARTED)
  return control.call('', method, args)
}
function ask(method, ...args) {
  return askOf('', method, args)
}
async function askOf(target, method, args) {
  if (!control) throw new PluginTestError(NOT_STARTED)
  return control.callAsync(target, method, args)
}
// How long an asynchronous call of a service may take before the test fails
// (the design's 30 seconds): an override, for the tool's own tests, is
// `RUTIS_TEST_CALLING_MS`.
function calling() {
  const given = Number(process.env.RUTIS_TEST_CALLING_MS)
  return Number.isFinite(given) && given > 0 ? given : 30_000
}

// `promise`, the call `service.method(args…)`, failing after `calling()`
// seconds: only that call fails. The timer is not counted, like the call
// itself (#997): a test whose call never returns ends at its own time limit,
// and `node --test` exits then, without waiting for the call (#933 §3.4).
// The tool's limit is the one a call running out of time meets while the
// test is still going.
function within(promise, service, method) {
  const limit = calling()
  let timer
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => {
      // From here the call keeps nothing alive either: the test fails now,
      // and the run ends even though the plugin never answers.
      held?.unref()
      reject(new PluginTestError(`${service}.${method}() did not return within ${limit / 1000}s`, {
        code: 'timeout',
        data: { service, method, limit: limit / 1000 },
      }))
    }, limit)
    timer.unref?.()
  })
  return Promise.race([promise, late]).finally(() => clearTimeout(timer))
}

// What the host says of the row `id` when it is not running: `{line, code?,
// data?}`, or `null` while it runs. A host or runtime older than 0.21 cannot
// say why, and the row is reported as up with no reason.
const OLD_HOST = id => `${id}: not running (this rutis-host is older than 0.21 and cannot say why; upgrade it)`
async function rowState(id) {
  try {
    return await ask('state', id)
  } catch (error) {
    if (!/has no method\b/.test(error?.message ?? '')) throw error
    return { line: OLD_HOST(id), code: 'not-running', data: { row: id } }
  }
}

// The name in the `package.json` nearest `file`, scope dropped
// (`@ana/wordcount` is `wordcount`): what a plugin is called when it
// declares no name of its own. `file` is a `file:` URL, as Node gives it,
// or a path, as Bun does.
const packages = new Map()
function packageName(file) {
  if (!file) return undefined
  let dir = dirname(String(file).startsWith('file:') ? fileURLToPath(file) : String(file))
  while (!packages.has(dir)) {
    let name
    try {
      name = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8')).name
    } catch {}
    if (typeof name === 'string' && name !== '') {
      packages.set(dir, name.includes('/') ? name.slice(name.lastIndexOf('/') + 1) : name)
      break
    }
    const up = dirname(dir)
    if (up === dir) {
      packages.set(dir, undefined)
      break
    }
    dir = up
  }
  return packages.get(dir)
}

// The names in `known` that `rutis::config::closest` would name for `name`
// (the rule the host uses): one edit for 3 to 6 characters, two for more,
// an edit being an insert, a delete, a replace or a swap of neighbours.
function closest(name, known) {
  const distance = (a, b) => {
    const rows = Array.from({ length: a.length + 1 }, (_, i) => [i])
    for (let j = 1; j <= b.length; j++) rows[0][j] = j
    for (let i = 1; i <= a.length; i++) {
      for (let j = 1; j <= b.length; j++) {
        const cost = a[i - 1] === b[j - 1] ? 0 : 1
        let best = Math.min(rows[i - 1][j] + 1, rows[i][j - 1] + 1, rows[i - 1][j - 1] + cost)
        if (i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1]) best = Math.min(best, rows[i - 2][j - 2] + 1)
        rows[i][j] = best
      }
    }
    return rows[a.length][b.length]
  }
  const allowed = name.length <= 2 ? 0 : name.length <= 6 ? 1 : 2
  let best
  let bestDistance = allowed + 1
  for (const candidate of known) {
    if (candidate === name) continue
    const d = distance(name, candidate)
    if (d < bestDistance) {
      bestDistance = d
      best = candidate
    }
  }
  return bestDistance <= allowed ? best : undefined
}

// The methods rutis sees on a service no declaration describes: its own
// and inherited functions, up to Object's, not the constructor.
function methodNames(object) {
  const names = new Set()
  for (let level = object; level != null && level !== Object.prototype && level !== Function.prototype; level = Object.getPrototypeOf(level)) {
    for (const name of Object.getOwnPropertyNames(level)) {
      if (name !== 'constructor' && typeof Object.getOwnPropertyDescriptor(level, name)?.value === 'function') names.add(name)
    }
  }
  return [...names]
}

// The test's services `services`, provided next to the plugins; the
// function that withdraws them.
async function provide(services) {
  const names = []
  try {
    for (const [name, object] of Object.entries(services)) {
      served.set(name, object)
      names.push(name)
      await ask('provide', name, methodNames(object))
    }
  } catch (error) {
    await withdraw(names)
    throw error
  }
  return () => withdraw(names)
}
async function withdraw(names) {
  for (const name of names.reverse()) {
    served.delete(name)
    await ask('withdraw', name)
  }
}

// The five ways to emit and `filter`, from the test's plugin; `keep`, the
// filter.
function emitters(keep) {
  // `<mode>(name, ...values)`, or `filter.<mode>(keep, name, ...values)`.
  const method = mode => keep ? [`filter.${mode}`, keep] : [mode]
  const sync = mode => (...args) => call(...method(mode), ...args)
  const async = mode => (...args) => ask(...method(mode), ...args)
  return {
    emit: (...args) => { sync('emit')(...args) },
    parallel: async('parallel'),
    serial: async('serial'),
    waterfall: Object.assign(async('waterfall'), {
      with: terminal => {
        if (typeof terminal !== 'function') throw new PluginTestError('waterfall.with needs a terminal function')
        return (...args) => async('waterfall.with')(terminal, ...args)
      },
    }),
    bail: sync('bail'),
    filter: predicate => {
      if (typeof predicate !== 'function') throw new PluginTestError('filter needs a predicate function')
      const { filter: _, ...five } = emitters(predicate)
      return five
    },
  }
}

// The module that exports `plugin` as default, as a real runtime loads it.
async function fileOf(plugin) {
  const file = plugin[FILE]
  let module
  try {
    module = file && await import(file)
  } catch {}
  if (module?.default !== plugin) {
    throw new PluginTestError(`load needs a plugin that its module exports as default${file ? `: ${file} does not` : ''}`)
  }
  return file
}

/**
 * Plugins on the host, sharing its bus. `services` are the test's, given
 * to every plugin that injects them. Not unloaded when the test that made
 * it ends (it failed before `unload`, say), it unloads then: the next test
 * finds none of its rows or services.
 */
export function host({ services = {} } = {}) {
  const rows = []
  let withdrawShared
  let closed = false
  const self = {
    /** The failures the host reported of the rows here (§5.6): `{ line }`. */
    async reported() { return (await Promise.all(rows.map(row => row.api.reported()))).flat() },
    /**
     * Load `plugin` as a row, with `config` and its own `services`; `id`,
     * the row's id; `isolate`, as a row's (`{ forecast: true }` or a label).
     */
    async load(plugin, { config, services: own = {}, id: rowId, isolate } = {}) {
      if (closed) throw new PluginTestError('the host is unloaded')
      // A definition a test double received: mounted as a row of the runtime
      // that made it, the same way a plugin module is. Anything else goes
      // through the checks a `definePlugin` result does.
      const received = isReceived(plugin)
      plugin = isPlugin(plugin) ? plugin : received ? plugin : plugin?.default
      if (!isPlugin(plugin) && !received) throw new PluginTestError('load needs a plugin made with definePlugin')
      if (!received && plugin.api > PLUGIN_API) {
        throw new PluginTestError(`the plugin needs plugin API ${plugin.api}; this SDK supports ${PLUGIN_API}`)
      }
      // The test that asked for this row may end while it is loading (it
      // failed at its timeout, say): the host unloads then (testEnded, at
      // the end of `host`), and the load gives up, taking what it made here
      // with it, rather than leave it to the next test (#997).
      const unloaded = async undo => {
        if (!closed) return
        await undo?.()
        await self.unload()
        throw new PluginTestError('the host is unloaded')
      }
      const file = received ? undefined : await fileOf(plugin)
      trace('load-start', { row: rowId ?? plugin.name ?? null, received })
      await unloaded()
      control = await runtime()
      await unloaded()
      withdrawShared ??= await provide(services)
      await unloaded()
      const withdrawOwn = await provide(own)
      await unloaded(withdrawOwn)
      // The row's id is the plugin's name: the one the test gives, else the
      // plugin's own, else its package's (a plugin module's `index.ts` takes
      // its package's name); `-2`, `-3`… while one is taken.
      const base = rowId ?? plugin.name ?? (received ? undefined : packageName(file))
      const options = { ...(base === undefined ? {} : { name: base }), ...(rowId === undefined ? {} : { id: rowId }), ...(isolate === undefined ? {} : { isolate }) }
      let id, provides
      try {
        if (received) {
          ({ id, provides } = await ask('loadDefinition', plugin, config ?? null, options))
        } else {
          id = await ask('load', file, config ?? null, options)
        }
      } catch (error) {
        trace('load-failed', { row: rowId ?? plugin.name ?? null, code: error?.code ?? null })
        await withdrawOwn()
        throw new PluginTestError(error?.message ?? String(error), { code: error?.code, data: error?.data })
      }
      trace('load-applied', { row: id })
      const row = loaded(id, received ? { provides } : plugin, withdrawOwn, received)
      await row.refresh()
      trace('load-refreshed', { row: id })
      rows.push(row)
      await unloaded()
      return row.api
    },
    /** Unload every row, latest first. */
    async unload() {
      trace('host-unload-start', { rows: rows.length })
      closed = true
      for (const row of [...rows].reverse()) await row.unload()
      await withdrawShared?.()
      withdrawShared = undefined
      trace('host-unload-end')
    },
    ...emitters(undefined),
  }
  testEnded?.(() => {
    trace('test-ended')
    // A test that timed out may leave a call that never returns: unloading
    // the row would wait for it forever. Give the unload a short budget,
    // then end this test host; the next `load` starts a fresh one (#1394).
    const unloading = self.unload().catch(() => {})
    let timer
    const settled = Promise.race([
      unloading,
      new Promise(resolve => {
        timer = setTimeout(() => {
          trace('host-unload-timeout')
          stopTestHost()
          resolve()
        }, 2_000)
        timer.unref?.()
      }),
    ])
    return settled.finally(() => {
      clearTimeout(timer)
      // Whatever this test left out (its timeout ended the test as the call
      // went out, say) keeps nothing of it running now: release those calls'
      // holds here, where the end of the test is certain (#1457).
      //
      // Every call of the test, not this host's: a hold is the session's (one
      // host, `held`, for the whole process, its `outgoing` given no host), and
      // `pending` is per test, cleared at `beforeEach`. The hosts of one test
      // end together, so each hook releases what the others' would — and the
      // one that is left is the one whose per-call hooks `node:test` dropped,
      // which a per-host release would leave held.
      for (const release of [...pending]) release()
    })
  })

  function loaded(id, plugin, withdrawOwn, received = false) {
    // This row's test listeners: withdrawn when it unloads.
    const mine = new Set()
    let unloaded = false
    // What the host last said of this row while it is not running: the line
    // `dev` prints for it, its code and data (#933). Kept here because
    // `service()` is synchronous and cannot ask.
    let away = null
    const refresh = async () => {
      away = unloaded ? null : await rowState(id)
      return away
    }
    const awayError = () => new PluginTestError(away.line, {
      code: away.code ?? 'not-running',
      data: away.data ?? { row: id },
    })
    const missingService = name => {
      const services = call('provided', id)
      const like = closest(name, services)
      const provides = services.length === 0 ? 'it provides nothing' : `it provides: ${services.join(', ')}`
      const hint = like === undefined ? '' : `; did you mean ${like}?`
      return new PluginTestError(`${id}: no such service ${name} (${provides}${hint})`, {
        code: 'no-service',
        data: { row: id, service: name, services },
      })
    }
    const shape = name => {
      if (away) throw awayError()
      if (!call('provided', id).includes(name)) throw missingService(name)
      return plugin.provides[name] ?? call('methods', name)
    }
    // Unload the row as the host does, then withdraw its services and the
    // test's listeners of it.
    const unload = async () => {
      if (unloaded) return
      trace('row-unload-start', { row: id })
      unloaded = true
      rows.splice(rows.indexOf(record), 1)
      await ask(received ? 'unloadDefinition' : 'unload', id)
      for (const off of [...mine]) off()
      await withdrawOwn()
      trace('row-unload-end', { row: id })
    }
    const api = {
      /** The row's id on the host. */
      row: id,
      /** The service `name` the plugin provides, as rutis sees it: its declared methods, or, undeclared, the object's methods, all async. */
      service(name) {
        if (unloaded) throw new PluginTestError('the plugin is unloaded')
        return Object.fromEntries(Object.entries(shape(name)).map(([method, kind]) => [method, kind === 'sync'
          ? (...args) => control.call(name, method, args)
          : (...args) => within(askOf(name, method, args), name, method)]))
      },
      /** The methods rutis sees on the service `name`: `{ method: 'sync' | 'async' }`. */
      methods: name => ({ ...shape(name) }),
      /**
       * What the row is doing while it is not running: `null` while it runs,
       * else the line `dev` prints (`waiting for llm (…)`, `failed in
       * apply: …` with where it was).
       */
      waiting: async () => (await refresh())?.line ?? null,
      /** The names of the services the plugin provides now. */
      provided: () => call('provided', id),
      /**
       * The failures the host reported of this row (a listener failing in an
       * `emit`, a filter): `{ line }`, `line` as the host prints it.
       */
      async reported() { return unloaded ? [] : (await ask('reported', id)).map(line => ({ line })) },
      /** The host this row is loaded on. */
      host: self,
      ...emitters(undefined),
      /**
       * Listen to the event `name` as a plugin next to it does, until the
       * returned function is called or the row unloads. Options as
       * `ctx.on`: `prepend`, `global`.
       */
      on(name, listener, options) {
        if (unloaded) throw new PluginTestError('the plugin is unloaded')
        if (typeof listener !== 'function') throw new PluginTestError('on needs a listener function')
        const target = `listener:${++nextListener}`
        served.set(target, listener)
        try {
          call('on', target, name, { prepend: Boolean(options?.prepend), global: Boolean(options?.global) })
        } catch (error) {
          served.delete(target)
          throw error
        }
        const off = () => {
          if (!mine.delete(off)) return
          // The runtime's listener goes first, then what answers for it here: a
          // call the host picked before it heard of the withdrawal finds no
          // listener there, instead of one that is gone (#1135).
          call('off', target)
          served.delete(target)
        }
        mine.add(off)
        return off
      },
      /** Change the row's config, as a host does. */
      async update(config) {
        if (unloaded) throw new PluginTestError('the plugin is unloaded')
        try {
          await ask('update', id, config ?? null)
        } catch (error) {
          throw new PluginTestError(error?.message ?? String(error), { code: error?.code, data: error?.data })
        }
      },
      /** Unload the row as the host does, then withdraw its services and the test's listeners of it. */
      unload,
    }
    const record = { api, unload, refresh }
    return record
  }

  return self
}

/**
 * Load `plugin` (what definePlugin returns, a module whose default export it
 * is, or a plugin definition a test double received) with `config` and the
 * services in `services`, on a `host()` of its own; `id` and `isolate`, as a
 * row's (as `host().load` takes them).
 */
export async function load(plugin, { config, services = {}, id, isolate } = {}) {
  const h = host({ services })
  const t = await h.load(plugin, { config, id, isolate }).catch(async error => {
    await h.unload()
    throw error
  })
  // Unloading it unloads its host too, with the test's services.
  t.unload = () => h.unload()
  return t
}
