'use strict'

const {test} = require('node:test')
const assert = require('node:assert/strict')
const path = require('node:path')
const os = require('node:os')
const fs = require('node:fs/promises')
const {inspect, setup, summary, reuse} = require('../src/setup')

async function fixture(t) {
    const cwd = await fs.mkdtemp(path.join(os.tmpdir(), 'Leanidx setup Ω '))
    t.after(() => fs.rm(cwd, {recursive: true, force: true}))
    const folder = {name: 'Demo', uri: {fsPath: cwd}}
    const values = {executable: process.execPath, includeDependencies: true, managedProfile: 'baseline'}
    const updates = []
    const settings = {
        get: key => values[key],
        inspect: key => ({globalValue: values[key]}),
        async update(key, value, target) {
            assert.equal(target, 'global')
            updates.push(key)
            if (value === undefined) delete values[key]
            else values[key] = value
        }
    }
    const inputs = [cwd, process.execPath]
    const picks = ['Enhanced', 'Save settings']
    const menus = [], messages = []
    const window = {
        async showInputBox({validateInput}) {
            assert.ok(await validateInput('relative'))
            const input = inputs.shift()
            assert.equal(await validateInput(input), undefined)
            return input
        },
        async showQuickPick(items, options) {
            menus.push({items, options})
            const choice = picks.shift()
            return items.find(item => item.label === choice)
        },
        withProgress: (_, task) => task({}, {onCancellationRequested: () => ({dispose() {}})}),
        showInformationMessage(message) { messages.push(message) }
    }
    await fs.writeFile(path.join(cwd, 'manifest.json'), '{}')
    const workspace = {getConfiguration: () => settings, isTrusted: true, workspaceFolders: [folder]}
    const vscode = {window, workspace, ConfigurationTarget: {Global: 'global'}, ProgressLocation: {}}
    const reports = []
    const run = (options = {}) => setup(vscode, folder, cwd, {appendLine() {}}, {probe: async options => {
        reports.push(options)
        return {mathlib: {available: true, sparse: 0, dense: 0, compatible: 0}}
    }, ...options})
    return {values, settings, updates, reports, run, picks, workspace, cwd, menus, messages}
}

test('setup shows three modes and keeps the advanced setting intact on cancel', async t => {
    const f = await fixture(t)
    f.values.managedProfile = 'sparse-bag'
    f.picks.length = 0
    await f.run()
    const {items, options} = f.menus[0]
    assert.deepEqual(items.filter(item => !item.install).map(item => [item.label, item.profile]), [
        ['Standard', 'sparse-both'], ['Enhanced', 'hpsearch'], ['Basic', 'baseline']
    ])
    assert.ok(items.some(item => item.install))
    assert.match(options.placeHolder, /Current mode is Sparse token overlap/)
    assert.deepEqual(f.updates, [])
})

test('Standard switches an explicit Basic selection without touching optional model paths', async t => {
    const f = await fixture(t)
    f.values.premiseBundle = 'old bundle'
    f.picks[0] = 'Standard'
    await f.run()
    assert.match(f.menus[0].options.placeHolder, /Current mode is Basic/)
    assert.match(f.menus[1].options.title, /^Standard ·/)
    assert.match(f.messages[0], /Saved Standard/)
    assert.deepEqual(f.updates, ['managedProfile'])
    assert.equal(f.values.managedProfile, 'sparse-both')
    assert.equal(f.reports.length, 1)
    assert.equal(f.reports[0].bundle, undefined)
    f.picks.push('Basic', 'Save settings')
    await f.run()
    assert.equal(f.values.managedProfile, 'baseline')
    assert.equal(f.values.premiseBundle, 'old bundle')
})

test('setup probes both assets before saving and activates the profile last', async t => {
    const f = await fixture(t)
    f.picks[1] = 'Save and start indexing'
    assert.equal(await f.run(), true)
    assert.equal(f.reports[0].bundle, undefined)
    assert.match(f.menus[1].options.title, /^Enhanced ·/)
    assert.equal(f.reports[1].root, undefined)
    assert.equal(f.reports[1].bundle, f.cwd)
    assert.equal(f.reports[1].ort, process.execPath)
    assert.equal(f.reports[1].profile, 'hpsearch')
    assert.deepEqual(f.updates, ['premiseBundle', 'ortLibrary', 'managedProfile'])
})

test('cancel after validation and disabled dependencies leave settings untouched', async t => {
    const f = await fixture(t)
    f.values.includeDependencies = false
    f.picks.pop()
    await f.run()
    assert.equal(f.reports.length, 2)
    assert.ok(f.reports.every(args => !args.root))
    assert.deepEqual(f.updates, [])
})

test('setup never probes in Restricted Mode or replaces a prebuilt index', async t => {
    const f = await fixture(t)
    f.workspace.isTrusted = false
    await assert.rejects(f.run(), /Trust/)
    f.workspace.isTrusted = true
    f.values.indexDirectory = f.cwd
    await assert.rejects(f.run(), /prebuilt/)
    assert.deepEqual(f.reports, [])
    assert.deepEqual(f.updates, [])
})

test('failed settings writes roll back earlier changes', async t => {
    const f = await fixture(t)
    f.values.premiseBundle = 'previous'
    const original = {...f.values}
    const update = f.settings.update
    f.settings.update = async (...args) => {
        if (args[0] === 'managedProfile') throw new Error('read only')
        await update(...args)
    }
    await assert.rejects(f.run(), /read only/)
    assert.deepEqual(f.values, original)
})

test('installation, disabled caching and actual pack reuse are distinct', () => {
    assert.match(summary({available: true, sparse: 2, dense: 1}, true), /2 sparse · 1 dense/)
    assert.match(summary({}, false), /disabled/)
    assert.match(summary({available: false}, true), /unavailable/)
    assert.match(summary({available: true, skipped: 2}, true), /2 unreadable/)
    assert.equal(reuse({reused_packages: 40, seeded_links: 0}), '')
    assert.match(reuse({seeded_links: 3, reused_pack_vectors: 9}), /3 files.*9 vectors/)
})

test('native setup rejects incomplete local bundles without publishing an index',
    {skip: !process.env.LEANIDX_TEST_BUNDLE || !process.env.LEANIDX_CLI}, async t => {
        const {cwd} = await fixture(t)
        const options = {bin: process.env.LEANIDX_CLI, root: cwd, cwd}
        assert.equal((await inspect(options)).profile, 'sparse-both')
        await assert.rejects(inspect({...options, profile: 'hpsearch', bundle: cwd}), /bundle schema/)
        assert.deepEqual(await fs.readdir(cwd), ['manifest.json'])
    })


test('deferred Mathlib setup lists packs without scanning or claiming compatibility', async t => {
    const f = await fixture(t)
    const run = () => f.run({deferComparison: true, probe: async options => {
        f.reports.push(options)
        return {mathlib: {available: true, sparse: 0, dense: 1,
            compared: !!options.root, dense_matches: options.root ? 1 : 0}}
    }})
    f.picks[0] = 'Standard'
    await run()
    assert.equal(f.reports.length, 1)
    assert.equal(f.reports[0].root, undefined)
    assert.match(f.messages[0], /Indexing will check/)
    const compare = f.menus[0].items.find(item => item.compare)
    assert.ok(compare)
    f.picks.push(compare.label, 'Enhanced', 'Save settings')
    await run()
    assert.deepEqual(f.reports.slice(1).map(o => o.root), [undefined, f.cwd, undefined])
    assert.equal(f.reports.at(-1).profile, 'hpsearch')
    assert.match(f.messages[1], /Compatible Mathlib pack detected/)
})

const enhanced = {installed: false, bytes: 148621928, model_file: 'model.zip', runtime_file: 'runtime.whl'}
function managedOptions(install, installed = false) {
    return {probe: async () => ({mathlib: {}, enhanced: {...enhanced, installed}}), install}
}

test('managed Enhanced needs a deliberate download choice, keeps settings unchanged on cancellation or failure', async t => {
    const f = await fixture(t)
    const before = {...f.values}
    f.picks.splice(1)
    await f.run(managedOptions(() => assert.fail('no consent')))
    assert.match(f.menus[1].items[0].description, /142 MiB/)
    assert.match(f.menus[1].items[0].detail, /Hugging Face/)
    f.picks.push('Enhanced', 'Download and enable Enhanced')
    await f.run(managedOptions(async () => false))
    f.picks.push('Enhanced', 'Download and enable Enhanced')
    await assert.rejects(f.run(managedOptions(async () => { throw new Error('bad digest') })), /bad digest/)
    assert.deepEqual(f.values, before)
    assert.deepEqual(f.updates, [])
})

test('damaged Enhanced offers repair instructions and preserves custom settings', async t => {
    const f = await fixture(t)
    f.values.premiseBundle = f.cwd
    f.picks[1] = 'Enhanced needs repair'
    await f.run({
        probe: async () => ({mathlib: {}, enhanced: {...enhanced, damaged: true, problem: 'Move desktop.ini aside.'}}),
        install: () => assert.fail('cannot install over damaged files')
    })
    assert.deepEqual(f.menus[1].items.map(x => x.label), ['Enhanced needs repair', 'Use custom paths'])
    assert.match(f.messages[0], /leanidx uninstall enhanced/)
    assert.match(f.messages[0], /desktop\.ini/)
    assert.deepEqual(f.updates, [])
})

test('verified managed install selects the native cache rather than trusting a persisted library path', async t => {
    const f = await fixture(t)
    f.values.premiseBundle = f.cwd
    f.values.ortLibrary = process.execPath
    f.picks.splice(1, 1, 'Download and enable Enhanced', 'Save and start indexing')
    let calls = 0
    const start = await f.run(managedOptions(async ({local, reuse}) => {
        calls++
        assert.equal(local, undefined)
        assert.ok(!reuse)
        return true
    }))
    assert.equal(calls, 1)
    assert.equal(start, true)
    assert.deepEqual(f.updates, ['premiseBundle', 'ortLibrary', 'managedProfile'])
    assert.equal(f.values.premiseBundle, '')
    assert.equal(f.values.ortLibrary, '')
    assert.equal(f.values.managedProfile, 'hpsearch')
})

test('reuse and local installation are offline, custom paths keep the original trusted probe', async t => {
    for (const action of ['Use installed Enhanced', 'Install from a local folder', 'Use custom paths']) {
        const f = await fixture(t)
        f.picks.splice(1, 0, action)
        let options
        const custom = action === 'Use custom paths'
        const reuse = action === 'Use installed Enhanced'
        await f.run(managedOptions(async o => { options = o; return true }, reuse))
        if (custom) {
            assert.equal(options, undefined)
            assert.equal(f.values.premiseBundle, f.cwd)
            assert.equal(f.values.ortLibrary, process.execPath)
        } else if (reuse) assert.equal(options.reuse, true)
        else assert.equal(options.local, f.cwd)
        assert.equal(f.values.managedProfile, 'hpsearch')
    }
})
