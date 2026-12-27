'use strict'

const {test} = require('node:test')
const assert = require('node:assert/strict')
const path = require('node:path')
const os = require('node:os')
const fs = require('node:fs/promises')
const {digest, install, installPack} = require('../src/packs')

const sha = 'ab'.repeat(32)
const receipt = {version: 1, op: 'install-mathlib', ok: true, sha256: sha,
    revision: 'c'.repeat(40), pack: 'leanidx-mathlib-1', declarations: 10}
const log = {appendLine() {}}

async function fixture(t, name = 'custom & Ω.zip') {
    const cwd = await fs.mkdtemp(path.join(os.tmpdir(), 'Leanidx packs '))
    t.after(() => fs.rm(cwd, {recursive: true, force: true}))
    const file = path.join(cwd, name)
    await fs.writeFile(file, 'unverified data')
    const uri = {scheme: 'file', fsPath: file}
    const messages = []
    const window = {
        showOpenDialog: () => [uri],
        showInputBox({validateInput}) {
            assert.ok(validateInput('xyz'))
            assert.equal(validateInput(sha), undefined)
            return ' ' + sha.toUpperCase() + '\n'
        },
        showInformationMessage(message, options, action) {
            messages.push(options?.detail || message)
            if (options?.modal) return action
        },
        withProgress({cancellable}, run) {
            assert.equal(cancellable, false)
            return run()
        }
    }
    const vscode = {workspace: {isTrusted: true}, window, ProgressLocation: {Notification: 15}}
    const options = {bin: process.execPath, cwd}
    return {window, uri, messages, vscode, file, options}
}

test('preview names select the distributor digest even for a replaced file', async t => {
    const {window, vscode, file, options, messages} = await fixture(t, 'leanidx-mathlib-58f6e1ab-v1.zip')
    window.showInputBox = assert.fail
    const pin = '5bdb34d7c64bd4d1d6dda744730b0931bf3d8cbbee9715fbd479e6c23add9cf6'
    await installPack(vscode, options, log, async (opts, selected, sha256) => {
        assert.equal(selected, file)
        assert.equal(sha256, pin)
        assert.ok(messages[0].includes(pin))
        return {...receipt, sha256}
    })
    assert.match(messages[1], /Installed sparse/)
})

test('custom packs require an independent digest and explicit confirmation', async t => {
    const {vscode, options, messages, file} = await fixture(t)
    for (const input of [undefined, '', 'x'.repeat(64), sha.slice(1), sha + '0', sha + ' archive.zip']) {
        assert.equal(digest(input), undefined)
    }
    await installPack(vscode, options, log, async (opts, selected, sha256) => {
        assert.equal(selected, file)
        assert.equal(sha256, sha)
        assert.ok(messages[0].includes(sha) && messages[0].includes(file))
        return {...receipt, pack: 'leanidx-mathlib-hp-1'}
    })
    assert.match(messages[1], /Installed dense/)
})

test('cancellation at each prompt leaves the installer idle', async t => {
    for (const step of ['showOpenDialog', 'showInputBox', 'showInformationMessage']) {
        const {vscode, window, options} = await fixture(t)
        window[step] = () => undefined
        assert.equal(await installPack(vscode, options, log, assert.fail), undefined)
    }
})

test('reject untrusted workspaces, remote URIs and non-files before prompting for a checksum', async t => {
    const {window, uri, vscode, options} = await fixture(t)
    window.showInputBox = assert.fail
    const run = () => installPack(vscode, options, log, assert.fail)
    vscode.workspace.isTrusted = false
    await assert.rejects(run, /Trust this workspace/)
    vscode.workspace.isTrusted = true
    uri.scheme = 'https'
    await assert.rejects(run, /regular ZIP/)
    uri.scheme = 'file'
    uri.fsPath = path.join(options.cwd, 'directory.zip')
    await fs.mkdir(uri.fsPath)
    await assert.rejects(run, /regular ZIP/)
    uri.fsPath = 'relative.zip'
    await assert.rejects(run, /regular ZIP/)
})

test('installer passes paths as separate arguments and checks the CLI receipt', async t => {
    const {file, options} = await fixture(t)
    const run = execute => install(options, file, sha, log, execute)
    assert.deepEqual(await run(async (bin, args, opts) => {
        assert.equal(bin, options.bin)
        assert.equal(opts.cwd, options.cwd)
        assert.ok(!opts.shell)
        assert.deepEqual(args, ['install-mathlib', file, '--sha256', sha, '--offline', '--json'])
        return {stdout: JSON.stringify(receipt)}
    }), receipt)
    for (const bad of [{ok: false}, {version: 2}, {op: 'setup'}, {sha256: 'c'.repeat(64)},
        {revision: ''}, {pack: 'unknown'}, {declarations: -1}]) {
        await assert.rejects(run(async () => ({stdout: JSON.stringify({...receipt, ...bad})})), /Cannot confirm/)
    }
    await assert.rejects(run(async () => ({stdout: '{'})), /Cannot confirm/)
    for (const [stderr, msg] of [['Mathlib pack SHA-256 mismatch', /rejected/],
        ['expected private cache directory owned by the current user', /LEANIDX_CACHE_DIR.*0700/],
        ['os error 112', /Insufficient space/], ['invalid zip', /installation failed/]]) {
        await assert.rejects(run(async () => { throw Object.assign(new Error(), {stderr}) }), msg)
    }
})
