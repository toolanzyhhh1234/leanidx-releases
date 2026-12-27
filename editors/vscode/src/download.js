'use strict'

const https = require('node:https')
const {createWriteStream} = require('node:fs')
const {pipeline} = require('node:stream/promises')

// Bound even a chunked response by the pinned compressed size. The native
// installer reopens the private file and verifies its own copy before parsing.
async function download({url, pack}, file, progress, signal, get = https.get) {
    const deadline = new AbortController()
    const cancel = () => deadline.abort()
    const timer = setTimeout(cancel, 10 * 60 * 1000)
    signal.addEventListener('abort', cancel)
    try {
        signal.throwIfAborted()
        const response = await new Promise((resolve, reject) => {
            const req = get(url, {signal: deadline.signal, timeout: 30000, rejectUnauthorized: true}, resolve)
            req.on('error', reject).on('timeout', cancel)
        })
        const length = response.headers['content-length']
        if (response.statusCode !== 200 || (length !== undefined && Number(length) !== pack.bytes)) {
            response.destroy()
            throw new Error('Unexpected mirror response')
        }
        let received = 0, percent = 0
        async function* bounded(stream) {
            for await (const chunk of stream) {
                received += chunk.length
                if (received > pack.bytes) throw new Error('Oversized response')
                const next = Math.floor(100 * received / pack.bytes)
                if (next > percent) {
                    progress.report({increment: next - percent, message: next + '%'})
                    percent = next
                }
                yield chunk
            }
            if (received !== pack.bytes) throw new Error('Incomplete response')
        }
        await pipeline(response, bounded, createWriteStream(file, {flags: 'wx', mode: 0o600}),
            {signal: deadline.signal})
    } catch (error) {
        if (signal.aborted) return
        if (error.code === 'ENOSPC') throw new Error('Insufficient space to download Mathlib.')
        if (deadline.signal.aborted) throw new Error('Mathlib download timed out. Retry or choose a local ZIP.')
        throw new Error('Cannot download ' + pack.file + '. Check your HTTPS mirror and connection or choose a local ZIP.')
    } finally {
        clearTimeout(timer)
        signal.removeEventListener('abort', cancel)
    }
}

module.exports = {download}
