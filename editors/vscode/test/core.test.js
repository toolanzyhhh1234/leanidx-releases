'use strict'

const {test} = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs/promises')
const path = require('node:path')
const os = require('node:os')
const {once, EventEmitter} = require('node:events')
const {scope, leanGoal} = require('../src/context')
const {Session, hitDescription, sourcePath, executable, toolchainPath} = require('../src/session')

async function fixture(t) {
    const tmp = await fs.mkdtemp(path.join(os.tmpdir(), 'leanidx editor Ω '))
    t.after(() => fs.rm(tmp, {recursive: true, force: true, maxRetries: 3}))
    const root = path.join(tmp, 'project with spaces')
    await fs.mkdir(root)
    return {tmp, root}
}

test('find the declaration start with nested comments, namespaces, attributes and CRLF', () => {
    const src = ['namespace A', 'section Test', 'namespace B', '@[simp]', 'private theorem one : True := by',
        '/- /- x -/', 'theorem fake', '-/', '  trivial', 'end B', 'end Test', 'example : True := by trivial']
    assert.deepEqual(scope('.lake\\packages\\lib\\My\\File.lean', src.join('\r\n'), 8),
        {file: 'My/File.lean', line: 4, thm: 'A.B.one'})
    assert.deepEqual(scope('Main.lean', src.join('\n'), 11), {file: 'Main.lean', line: 12, thm: ''})
})

test('optional Lean extension uses UTF-16 position and first goal, then degrades gracefully', async () => {
    const position = {line: 2, character: 9}
    const editor = {document: {version: 5, uri: 'file:///Main.lean'}}
    const ext = {isActive: false}
    const v = {window: {activeTextEditor: editor}, extensions: {getExtension: () => ext}}
    const read = () => leanGoal(v, editor, position, 5, 20)
    assert.equal(await read(), undefined)
    ext.isActive = true
    ext.exports = {lean4EnabledFeatures: new Promise(() => {})}
    assert.equal(await read(), undefined)
    let called
    const client = {sendRequest: (...args) => { called = args; return {goals: ['⊢ P', '⊢ Q']} }}
    ext.exports.lean4EnabledFeatures = Promise.resolve({clientProvider: {getActiveClient: () => client}})
    assert.equal(await read(), '⊢ P')
    assert.deepEqual(called, ['$/lean/plainGoal', {position, textDocument: {uri: editor.document.uri}}])
    client.sendRequest = () => Promise.reject(new Error('offline'))
    assert.equal(await read(), undefined)
    editor.document.version++
    assert.equal(await read(), undefined)
})

test('reject traversal, absolute and symlink source locations, and workspace PATH entries', async t => {
    const {tmp, root} = await fixture(t)
    await fs.writeFile(path.join(root, 'File.lean'), '')
    assert.equal(await sourcePath(root, 'File.lean'), await fs.realpath(path.join(root, 'File.lean')))
    for (const name of ['../File.lean', 'path/../File.lean', 'File.lean:alt.lean', '//host/File.lean', 'foo.js', 'C:\\File.lean']) {
        await assert.rejects(sourcePath(root, name))
    }
    if (process.platform !== 'win32') {
        await fs.writeFile(path.join(tmp, 'Other.lean'), '')
        await fs.symlink(path.join(tmp, 'Other.lean'), path.join(root, 'link.lean'))
        await assert.rejects(sourcePath(root, 'link.lean'))
    }
    await fs.writeFile(path.join(root, process.platform === 'win32' ? 'leanidx.exe' : 'leanidx'), '', {mode: 0o700})
    await assert.rejects(executable('', [root], root))
    await assert.rejects(executable('./leanidx', [root]))
})

test('external locations require a matching toolchain root and module', async t => {
    const {tmp, root} = await fixture(t)
    const source = path.join(tmp, 'lean')
    await fs.mkdir(path.join(source, 'Init'), {recursive: true})
    await assert.rejects(toolchainPath(source))
    await assert.rejects(toolchainPath('lean'))
    await fs.writeFile(path.join(source, 'Init.lean'), '')
    const toolchain = await toolchainPath(source)
    const file = path.join(toolchain, 'Init', 'Core.lean')
    await fs.writeFile(file, '')
    const rel = '../lean/Init/Core.lean'
    assert.equal(await sourcePath(root, rel, toolchain, 'Init.Core'), file)
    await assert.rejects(sourcePath(root, rel, toolchain, 'Std.Core'))
    await assert.rejects(sourcePath(root, rel, toolchain, 'Init...Core'))
    await assert.rejects(sourcePath(root, rel))
    if (process.platform !== 'win32') {
        await fs.writeFile(path.join(tmp, 'Private.lean'), '')
        await fs.symlink(path.join(tmp, 'Private.lean'), path.join(source, 'Init', 'Escape.lean'))
        await assert.rejects(sourcePath(root, '../lean/Init/Escape.lean', toolchain, 'Init.Escape'))
    }
})

const bin = process.env.LEANIDX_CLI

test('offline CLI startup, scoped retrieval, save, reload, stop and read-only reconnect',
    {skip: !bin, timeout: 60000}, async t => {
        const {root, tmp} = await fixture(t)
        const file = path.join(root, 'Main.lean')
        const index = path.join(tmp, 'private index')
        const options = {bin, root, cwd: tmp, index, includeDeps: true}
        const write = name => fs.writeFile(file, 'import Lib\ntheorem ' + name + ' : True := Lib.first\n')
        const dir = path.join(root, '.lake/packages/lib')
        await fs.mkdir(dir, {recursive: true})
        await fs.writeFile(path.join(dir, 'Lib.lean'), 'theorem Lib.first : True := by trivial\n')
        await write('initial')
        const changes = new EventEmitter()
        const events = {log: () => {}, failed: err => changes.emit('error', err), published: info => changes.emit('update', info)}
        const live = new Session(options, events)
        t.after(() => live.dispose())
        const [search, goal] = await Promise.all([
            live.request({op: 'search', query: 'initial'}),
            live.request({op: 'premises', file: 'Main.lean', line: 2, state: '⊢ True'})
        ])
        assert.equal(search.hits[0].name, 'initial')
        assert.deepEqual(goal.hits.map(x => x.name), ['Lib.first'])
        assert.equal(live.children.size, 2)
        assert.ok(!live.reader.spawnargs.includes('--dense-backend'))
        const ready = once(changes, 'update')
        await write('replacement')
        const [next] = await ready
        assert.notEqual(next.generation, search.generation)
        const updated = await live.request({op: 'search', query: 'replacement'})
        assert.equal(updated.generation, next.generation)
        assert.equal(updated.hits[0].name, 'replacement')
        const rules = path.join(root, '.leanidxignore')
        const publish = async change => {
            const ready = once(changes, 'update')
            await change()
            const [info] = await ready
            const result = await live.request({op: 'search', query: 'replacement'})
            assert.equal(result.generation, info.generation)
            return result
        }
        const hidden = await publish(() => fs.writeFile(rules, '*.lean\n'))
        assert.ok(!hidden.hits.some(hit => hit.name === 'replacement'))
        assert.equal((await live.request({op: 'search', query: 'Lib.first'})).hits[0].name, 'Lib.first')
        const included = await publish(() => fs.writeFile(rules, '*.lean\n!Main.lean\n'))
        assert.equal(included.hits[0].name, 'replacement')
        await publish(() => fs.writeFile(rules, '/Main.lean\n'))
        const restored = await publish(() => fs.unlink(rules))
        assert.equal(restored.hits[0].name, 'replacement')
        const closed = Array.from(live.children, child => once(child, 'close'))
        live.dispose()
        for (const [code, signal] of await Promise.all(closed)) {
            assert.equal(code, 0)
            assert.equal(signal, null)
        }
        await assert.rejects(live.request({op: 'health'}))
        const reader = new Session({...options, external: true, threads: 4}, events)
        t.after(() => reader.dispose())
        assert.equal((await reader.request({op: 'health'})).generation, restored.generation)
        assert.equal(reader.children.size, 1)
        assert.deepEqual(reader.reader.spawnargs.slice(-2), ['--threads', '4'])
        const done = once(reader.reader, 'close')
        reader.dispose()
        await done
    })


test('managed index optionally includes installed Lean sources without invoking Lean',
    {skip: !bin, timeout: 60000}, async t => {
        const {root, tmp} = await fixture(t)
        const toolchain = path.join(tmp, 'Lean sources')
        await fs.mkdir(toolchain)
        await fs.writeFile(path.join(toolchain, 'Init.lean'), 'theorem FromInit : True := by trivial\n')
        await fs.writeFile(path.join(root, 'Main.lean'), 'theorem Local : True := FromInit\n')
        const options = {bin, root, cwd: tmp, index: path.join(tmp, 'index'), includeDeps: true,
            toolchain: await toolchainPath(toolchain)}
        const live = new Session(options, {log() {}, failed() {}, published() {}})
        t.after(() => live.dispose())
        const {hits} = await live.request({op: 'premises', file: 'Main.lean', line: 1, state: '⊢ True'})
        assert.deepEqual(hits.map(x => x.name), ['FromInit'])
        assert.equal(await sourcePath(root, hits[0].file, options.toolchain, hits[0].module),
            path.join(options.toolchain, 'Init.lean'))
        const closed = Array.from(live.children, child => once(child, 'close'))
        live.dispose()
        await Promise.all(closed)
    })

test('managed default upgrades a baseline snapshot and preserves explicit fallback', {skip: !bin}, async t => {
    const {root, tmp} = await fixture(t)
    await fs.writeFile(path.join(root, 'Main.lean'), 'theorem first : True := by trivial\n')
    const index = path.join(tmp, 'index')
    const setting = require('../package.json').contributes.configuration.properties['leanidx.managedProfile']
    assert.equal(setting.default, 'sparse-both')
    let previous
    for (const [profile, expected, changed] of [
        ['baseline', 'baseline', true], [undefined, 'sparse-both', true],
        ['sparse-both', 'sparse-both', false], ['baseline', 'baseline', true]
    ]) {
        const live = new Session({bin, root, cwd: tmp, index, profile, bundle: 'stale-dense-bundle'},
            {log() {}, failed() {}, published() {}})
        try {
            const health = await live.request({op: 'health'})
            assert.equal(health.profile, expected)
            assert.equal(health.generation !== previous, changed)
            previous = health.generation
            for (const child of live.children) assert.ok(!child.spawnargs.includes('--premise-bundle'))
            const result = await live.request({op: 'premises', state: '⊢ True'})
            assert.equal(result.hits[0].name, 'first')
        } finally {
            const closed = Array.from(live.children, child => once(child, 'close'))
            live.dispose()
            await Promise.all(closed)
        }
    }
})

test('retired dense settings cannot launch a managed watcher', async () => {
    for (const profile of ['hpsearch-unified', 'hpsearch-bag', 'hpsearch-both']) {
        const live = new Session({profile, bundle: 'old bundle'}, {})
        await assert.rejects(live.start(), /Set Up Leanidx/)
        assert.equal(live.children.size, 0)
    }
})

test('custom sparse ranking still requires an explicit model path before spawning the CLI', async () => {
    const live = new Session({profile: 'sparse-bag'}, {})
    await assert.rejects(live.start(), /Premise Bundle/)
    assert.equal(live.children.size, 0)
})

test('dependency polling is opt-in and only reaches managed writers with dependencies', async () => {
    const setting = require('../package.json').contributes.configuration.properties['leanidx.pollDependencies']
    assert.equal(setting.default, false)
    assert.equal(setting.scope, 'machine')
    for (const options of [{includeDeps: true}, {includeDeps: true, pollDependencies: true},
        {includeDeps: false, pollDependencies: true}, {external: true, includeDeps: true, pollDependencies: true}]) {
        const live = new Session(options, {published() {}})
        let writer
        live.launch = (args, line) => {
            if (args[0] === 'index') {
                writer = args
                line({ok: true, op: 'index', generation: 'ready'})
            }
            return args
        }
        await live.start()
        if (options.external) assert.equal(writer, undefined)
        else assert.equal(writer.includes('--poll-deps'), Boolean(options.includeDeps && options.pollDependencies))
        assert.ok(!live.reader.includes('--poll-deps'))
    }
})

test('dense backend selection applies only to managed hpsearch and external readers', async () => {
    const setting = require('../package.json').contributes.configuration.properties['leanidx.denseBackend']
    assert.equal(setting.default, 'cpu')
    assert.deepEqual(setting.enum, ['cpu', 'metal', 'cuda'])
    for (const denseBackend of [...setting.enum, 'unknown']) {
        for (const profile of ['baseline', 'sparse-both', 'hpsearch', undefined]) {
            const external = !profile
            const live = new Session({profile, denseBackend, external, bundle: 'bundle'}, {published() {}})
            live.launch = (args, line) => {
                if (args[0] === 'index') {
                    assert.ok(!args.includes('--dense-backend'))
                    line({ok: true, op: 'index', generation: 'ready'})
                }
                return args
            }
            await live.start()
            const flag = live.reader.indexOf('--dense-backend')
            if ((external || profile === 'hpsearch') && ['metal', 'cuda'].includes(denseBackend)) {
                assert.ok(flag > 0)
                assert.equal(live.reader[flag + 1], denseBackend)
            } else {
                assert.equal(flag, -1)
            }
        }
    }
})

const bundle = process.env.LEANIDX_TEST_BUNDLE
for (const profile of ['sparse-both', 'hpsearch']) {
    test('native managed profile and reader use ' + profile, {skip: !bin || !bundle, timeout: 60000}, async t => {
        const {root, tmp} = await fixture(t)
        await fs.writeFile(path.join(root, 'Main.lean'), 'theorem first : True := by trivial\n')
        const options = {bin, root, cwd: tmp, index: path.join(tmp, 'index'), profile, bundle,
            ort: process.env.LEANIDX_TEST_ORT, threads: 2, denseBackend: 'metal'}
        const live = new Session(options, {log() {}, failed() {}, published() {}})
        t.after(() => live.dispose())
        const health = await live.request({op: 'health'})
        assert.equal(health.profile, profile)
        assert.equal(live.reader.spawnargs.includes('--dense-backend'), profile === 'hpsearch')
        for (const child of live.children) {
            if (child !== live.reader) assert.ok(!child.spawnargs.includes('--dense-backend'))
        }
        const result = await live.request({op: 'premises', file: 'Main.lean', line: 2, state: '⊢ True'})
        assert.deepEqual(result.hits.map(hit => hit.name), ['first'])
        const closed = Array.from(live.children, child => once(child, 'close'))
        live.dispose()
        await Promise.all(closed)
    })
}

test('private hits distinguish an imported helper from a local or unscoped result', () => {
    const hit = {module: 'Helpers', line: 4}
    assert.equal(hitDescription(hit), 'Helpers · 4')
    hit.private = true
    assert.equal(hitDescription(hit), 'Private · Helpers · 4')
    assert.equal(hitDescription({...hit, same_module: true}), 'Private · Helpers · 4')
    assert.equal(hitDescription({...hit, same_module: false}), 'Private · other module · Helpers · 4')
})

test('managed mode switches wait for the previous watcher even across a cancelled startup',
    {skip: !bin, timeout: 60000}, async t => {
        const {root, tmp} = await fixture(t)
        await fs.writeFile(path.join(root, 'Main.lean'), 'theorem demo : True := by trivial\n')
        const options = {bin, root, cwd: tmp, index: path.join(tmp, 'index')}
        const events = {log() {}, failed() {}, published() {}}
        const create = profile => new Session({...options, profile}, events)
        let live = create('baseline')
        try {
            await live.start()
            for (let i = 0; i < 12; i++) {
                const previous = live
                previous.dispose()
                if (i % 2) {
                    const cancelled = create('baseline')
                    const starting = cancelled.start()
                    cancelled.dispose()
                    await assert.rejects(starting, /stopped/)
                    assert.equal(cancelled.children.size, 0)
                }
                const profile = i % 2 ? 'baseline' : 'sparse-both'
                live = create(profile)
                const health = await live.request({op: 'health'})
                assert.equal(health.profile, profile)
                assert.equal(previous.children.size, 0)
            }
        } finally {
            // Windows holds the fixture's working directory until both
            // children exit. Finish shutdown before the fixture cleanup hook.
            await live.dispose()
        }
    })

test('platform packages prefer an explicit override, then their engine, and never fall through to PATH', async t => {
    const {tmp, root} = await fixture(t)
    const target = process.platform + '-' + process.arch
    const name = process.platform === 'win32' ? 'leanidx.exe' : 'leanidx'
    const external = path.join(tmp, name)
    const extension = path.join(tmp, 'installed extension')
    const bin = path.join(extension, 'bin')
    await fs.mkdir(bin, {recursive: true})
    const file = path.join(bin, name)
    await fs.writeFile(external, '', {mode: 0o755})
    assert.equal(await executable('', [root], tmp), await fs.realpath(external))
    await assert.rejects(executable('', [root], tmp, target, extension), /missing or inaccessible/)
    await fs.writeFile(file, '', {mode: 0o755})
    assert.equal(await executable('', [root], tmp, target, extension), await fs.realpath(file))
    assert.equal(await executable(external, [root], tmp, target, extension), external)
    await assert.rejects(executable('', [root], tmp, 'wrong-arch', extension), /workspace host/)
    if (process.platform !== 'win32') {
        await fs.chmod(file, 0o600)
        await assert.rejects(executable('', [root], tmp, target, extension), /missing or inaccessible/)
        await fs.unlink(file)
        await fs.symlink(external, file)
        await assert.rejects(executable('', [root], tmp, target, extension), /missing or inaccessible/)
    }
})
