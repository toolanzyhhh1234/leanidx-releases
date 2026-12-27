'use strict'

const {test} = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs/promises')
const os = require('node:os')
const path = require('node:path')
const {EventEmitter} = require('node:events')
const {Readable} = require('node:stream')
const {catalog, discover, packSource, projectRevision} = require('../src/catalog')
const {download} = require('../src/download')
const {installPack} = require('../src/packs')

const entry = {name: 'mathlib', type: 'git', rev: catalog[1].revision}
const mirror = 'https://example.org/private'
const settings = globalValue => ({inspect: key => {
    assert.equal(key, 'mathlibPackSource')
    return {globalValue, workspaceValue: 'https://untrusted.invalid/'}
}})

async function fixture(t) {
    const root = await fs.mkdtemp(path.join(os.tmpdir(), 'leanidx catalog Ω '))
    t.after(() => fs.rm(root, {recursive: true, force: true}))
    const manifest = path.join(root, 'lake-manifest.json')
    const write = packages => fs.writeFile(manifest, JSON.stringify({packages}))
    await write([entry])
    return {root, manifest, write}
}

test('discovery requires one exact Mathlib Git pin, ignores inputRev and untrusted URLs', async t => {
    const {root, manifest, write} = await fixture(t)
    for (const packages of [[], null, [entry, entry], [{...entry, type: 'path'}],
        [{...entry, rev: entry.rev.slice(0, 8), inputRev: entry.rev}], [{...entry, name: 'another'}]]) {
        await write(packages)
        assert.equal(await projectRevision(root), undefined)
    }
    await fs.writeFile(manifest, '{')
    assert.equal(await projectRevision(root), undefined)
    await write([{...entry, rev: entry.rev.slice(0, 8) + '0'.repeat(32)}])
    assert.equal((await discover(root, settings(mirror))).choices, undefined)
    await write([{...entry, rev: entry.rev.toUpperCase(), url: 'https://untrusted.invalid/'}])
    assert.deepEqual((await discover(root, settings())).choices, [])
    const {choices} = await discover(root, settings(mirror))
    assert.equal(choices.length, 3)
    for (const {pack, url} of choices) {
        assert.equal(pack.revision, entry.rev)
        assert.equal(url.href, mirror + '/' + pack.file)
        assert.match(pack.sha, /^[0-9a-f]{64}$/)
    }
    await write([{...entry, rev: catalog[0].revision}])
    assert.equal((await discover(root, settings(mirror))).choices.length, 1)
})

test('a configured folder offers only exact local catalog files of the expected size', async t => {
    const {root} = await fixture(t)
    const pack = catalog[1]
    const file = path.join(root, pack.file)
    await fs.writeFile(file, 'incomplete')
    assert.deepEqual((await discover(root, settings(root))).choices, [])
    await fs.truncate(file, pack.bytes)
    const {choices} = await discover(root, settings(root))
    assert.equal(choices.length, 1)
    assert.equal(choices[0].file, file)
    assert.equal(choices[0].url, undefined)
})

test('mirror rejects plaintext, credentials, query strings, fragments and relative paths', () => {
    for (const url of ['http://example.org', 'https://user:pass@example.org', mirror + '?key=test',
        mirror + '#test', mirror + '\n', 'file:///tmp', 'relative/path', 'https:///', 'https://host\\path']) {
        assert.throws(() => packSource(url))
    }
})

function response(body, statusCode = 200, headers = {}) {
    return (url, options, callback) => {
        assert.equal(url.protocol, 'https:')
        assert.equal(options.rejectUnauthorized, true)
        callback(Object.assign(Readable.from(body.map(s => Buffer.from(s))), {statusCode, headers}))
        return new EventEmitter()
    }
}

test('transfer bounds chunked bodies, refuses redirects and reports progress', async t => {
    const {root} = await fixture(t)
    const request = {url: new URL(mirror), pack: {file: 'test.zip', bytes: 4}}
    const signal = new AbortController().signal
    let percent = 0
    const progress = {report: ({increment}) => { percent += increment }}
    const file = path.join(root, 'complete')
    await download(request, file, progress, signal, response(['ab', 'cd']))
    assert.equal(await fs.readFile(file, 'utf8'), 'abcd')
    assert.equal(percent, 100)
    const bad = [response(['abcd'], 302), response(['abcd'], 404), response(['a']),
        response(['ab', 'cde']), response(['abcd'], 200, {'content-length': '9'})]
    for (const [i, get] of bad.entries()) {
        await assert.rejects(download(request, file + i, progress, signal, get), /Cannot download/)
    }
})

test('download requires explicit selection, reuses pinned installer and clears staging on every exit', async t => {
    const {root} = await fixture(t)
    const discovery = await discover(root, settings(mirror))
    const options = {cwd: root, discovery}
    const before = await fs.readdir(root)
    for (const mode of ['dismiss', 'abort', 'offline', 'mismatch', 'success']) {
        const calls = []
        let cancel
        const window = {
            showQuickPick(items) {
                assert.ok(!items[0].url)
                if (mode !== 'dismiss') return items.find(item => item.url)
            },
            withProgress: (_, task) => task({}, {onCancellationRequested(fn) {
                cancel = fn
                return {dispose() {}}
            }}),
            showInformationMessage() { calls.push('installed') }
        }
        const vscode = {workspace: {isTrusted: true}, window, ProgressLocation: {}}
        const transfer = async (choice, file, _, signal) => {
            calls.push('transfer')
            await fs.writeFile(file, 'data')
            if (mode === 'abort') { cancel(); assert.ok(signal.aborted) }
            if (mode === 'offline') throw new Error('offline')
        }
        const run = async (_, file, sha) => {
            calls.push('verify')
            assert.equal(await fs.readFile(file, 'utf8'), 'data')
            assert.equal(sha, catalog[1].sha)
            if (mode === 'mismatch') throw new Error('mismatch')
            return {revision: entry.rev, declarations: 1, pack: 'leanidx-mathlib-1'}
        }
        const result = installPack(vscode, options, {appendLine() {}}, run, transfer)
        if (['offline', 'mismatch'].includes(mode)) await assert.rejects(result, new RegExp(mode))
        else await result
        assert.deepEqual(calls, mode === 'dismiss' ? [] : mode === 'success' ? ['transfer', 'verify', 'installed']
            : mode === 'mismatch' ? ['transfer', 'verify'] : ['transfer'])
        assert.deepEqual(await fs.readdir(root), before)
    }
})
