import { createHash, timingSafeEqual } from 'node:crypto'
import { isIP } from 'node:net'

export const MOBILE_WS_PROTOCOL = 3
export const isMobileSecret = value => typeof value === 'string' && /^[A-Za-z0-9_-]{43}$/.test(value)
export const digestMobileSecret = value => createHash('sha256').update(value).digest('hex')

export function matchesMobileAccessKey(header, key) {
    if (typeof header !== 'string' || !/^Bearer [A-Za-z0-9_-]{43}$/.test(header) || !/^[a-f0-9]{64}$/.test(key?.tokenHash || '')) return false
    const actual = Buffer.from(digestMobileSecret(header.slice(7)), 'hex')
    return timingSafeEqual(actual, Buffer.from(key.tokenHash, 'hex'))
}

function canonicalIp(value) {
    if (typeof value !== 'string' || !isIP(value)) return ''
    if (isIP(value) === 4) return value
    const address = new URL(`http://[${value}]/`).hostname.slice(1, -1)
    const mapped = address.match(/^::ffff:([\da-f]{1,4}):([\da-f]{1,4})$/)
    if (mapped) {
        const high = parseInt(mapped[1], 16), low = parseInt(mapped[2], 16)
        return `${high >> 8}.${high & 255}.${low >> 8}.${low & 255}`
    }
    return address
}

export function mobilePeer(request, trustProxy) {
    const remote = canonicalIp(request.socket.remoteAddress)
    if (!remote) return null
    if (!trustProxy) return remote
    // The listener is loopback-only; proxy mode deliberately requires an explicit
    // TLS assertion and one overwritten client IP. Never accept an XFF chain.
    if (!['127.0.0.1', '::1'].includes(remote) || request.headers['x-forwarded-proto'] !== 'https') return null
    return canonicalIp(request.headers['x-forwarded-for']) || null
}

export function writeMobileConsoleSecret(stdout, label, token) {
    // Only intentional one-time console disclosure. Keep secrets out of pluginLogger
    // and chat replies. Service supervisors may still capture stdout.
    stdout.write(`\n[AI-Plugin] ${label}\n${token}\n`)
}
