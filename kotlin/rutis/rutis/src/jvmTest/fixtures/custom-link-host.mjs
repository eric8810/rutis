// A Node host for the Kotlin custom-link interop test: it accepts the
// app's channel on a Unix socket, offers services/events, and calls the
// `greeting` service the Kotlin app announces. It prints `service:<value>`
// once the call returns, which is the value the test asserts.
import { createConnection } from 'node:net'
import { createHash } from 'node:crypto'
import { Session } from '../../../../../../node/rutis-runtime/src/session.mjs'

const path = process.argv[2]
const largeThenSmall = process.argv[3] === 'large-then-small'
const socket = createConnection(path)
let buffered = ''
let session
let echoTested = false

const digest = value => createHash('sha256').update(value).digest('hex')
const nonuniform = size => {
    const parts = []
    for (let at = 0; at < size; at += 4) parts.push(`x${at.toString(36)}y`)
    return parts.join('').slice(0, size)
}
socket.setNoDelay(true)
socket.on('error', () => {})
socket.on('connect', () => process.stdout.write('ready\n'))
socket.on('data', data => {
    buffered += data
    for (let end = buffered.indexOf('\n'); end >= 0; end = buffered.indexOf('\n')) {
        const line = buffered.slice(0, end)
        buffered = buffered.slice(end + 1)
        session.receive(JSON.parse(line))
    }
})
socket.on('close', () => process.exit(0))

session = new Session({
        send: text => socket.write(text + '\n'),
        pump: () => { throw new Error('a synchronous call is not expected here') },
        dispatch: async (target, method, args) => {
            if (target === '' && method === 'link.offers') return null
            if (target === '' && method === 'services.announce') {
                const service = args[0]?.service
                if (service && typeof service.say === 'function') {
                    const value = await session.callFunctionAsync(service.say, [])
                    process.stdout.write(`service:${value}\n`)
                }
                if (service && typeof service.echo === 'function' && !echoTested) {
                    echoTested = true
                    for (const label of largeThenSmall ? [17] : [16, 17]) {
                        const size = label * 1024 * 1024
                        const value = nonuniform(size)
                        const got = await session.callFunctionAsync(service.echo, [value])
                        const expected = digest(value)
                        if (got.length !== size || digest(got) !== expected) {
                            throw new Error(`echo ${label} MiB came back wrong`)
                        }
                        process.stdout.write(`echo${label}:${expected}\n`)
                    }
                    if (largeThenSmall) {
                        const small = 'after the chunked transfer'
                        if (await session.callFunctionAsync(service.echo, [small]) !== small) throw new Error('small echo came back wrong')
                        process.stdout.write('small:ok\n')
                    }
                    const calls = await session.callFunctionAsync(service.count, [])
                    process.stdout.write(`count:${calls}\n`)
                    process.stdout.write('done\n')
                }
                return null
            }
            if (target === '' && (method === 'services.withdraw' || method === 'events.on' || method === 'events.off')) return null
            throw new Error(`no ${target}/${method}`)
        },
        abort: error => {
            process.stderr.write(`session fault: ${error?.message ?? error}\n`)
            process.exit(1)
        },
        endpoint: { local: 'node', expected: 'pad' },
    })
session.start()
session.ready.then(() =>
    session.invokeAsync('', 'link.offers', [{
        families: ['services', 'events'],
        version: 1,
        since: { services: 1, events: 1 },
    }]),
)
session.ready.catch(error => {
    process.stderr.write(`handshake failed: ${error?.message ?? error}\n`)
    process.exit(1)
})
