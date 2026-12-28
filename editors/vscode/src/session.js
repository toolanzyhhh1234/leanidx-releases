'use strict'

const {spawn} = require('node:child_process')
const {constants, promises: fs} = require('node:fs')
const path = require('node:path')
const {createInterface} = require('node:readline')

// Keep persisted CLI identifiers separate from the names shown in VS Code.
const manifest = require('../package.json')
const modes = manifest.contributes.configuration.properties['leanidx.managedProfile']
const DEFAULT_PROFILE = modes.default
function modeName(profile = DEFAULT_PROFILE) {
    return modes.enumItemLabels[modes.enum.indexOf(profile)] ?? profile
}

function needsBundle(profile) {
    return profile !== 'baseline' && profile !== DEFAULT_PROFILE
}

function inside(root, file) {
    const relative = path.relative(root, file)
    return relative !== '..' && !relative.startsWith('..' + path.sep) && !path.isAbsolute(relative)
}

async function toolchainPath(directory) {
    if (!directory) return undefined
    if (!path.isAbsolute(directory)) throw new Error('Use an absolute Lean toolchain source path.')
    const base = await fs.realpath(directory)
    await sourcePath(base, 'Init.lean')
    return base
}

async function sourcePath(root, file, toolchain, module) {
    // A toolchain entry can be relative to the project or on another drive.
    // Derive its only allowed target from the module inside the machine setting.
    // Never stat a path outside the project based on an index entry alone.
    if (toolchain && typeof file === 'string' && (file.startsWith('../') || path.isAbsolute(file)) &&
        typeof module === 'string' && /^(Init|Lean|Std)(?:\.[^.\\/:\0]+)*$/.test(module)) {
        const name = module.replaceAll('.', '/') + '.lean'
        const resolved = path.resolve(await fs.realpath(root), file)
        if (path.relative(path.join(toolchain, name), resolved) === '') {
            return sourcePath(toolchain, name)
        }
    }
    if (typeof file !== 'string' || !file.endsWith('.lean') || /[:\\\0]/.test(file) ||
        file.startsWith('/') || file.split('/').some(part => !part || part === '..' || part === '.')) {
        throw new Error('This result is outside the project. Copy its name instead.')
    }
    const source = await fs.realpath(path.join(root, file))
    if (!inside(await fs.realpath(root), source) || !source.endsWith('.lean') || !(await fs.stat(source)).isFile()) {
        throw new Error('Cannot open a source outside the project.')
    }
    return source
}

async function executable(configured, roots, search = process.env.PATH || '',
    target = manifest.leanidxTarget, extension = path.join(__dirname, '..')) {
    if (configured) {
        if (!path.isAbsolute(configured)) throw new Error('Set leanidx.executable to an absolute path.')
        return configured
    }
    const name = process.platform === 'win32' ? 'leanidx.exe' : 'leanidx'
    // Only the packaging step declares a target. Never probe the workspace or
    // silently run a different PATH binary if a bundled install is damaged.
    if (target !== undefined) {
        if (target !== process.platform + '-' + process.arch) {
            throw new Error('Install the Leanidx extension for this workspace host (' + process.platform + '-' + process.arch + ').')
        }
        try {
            const bin = path.join(await fs.realpath(extension), 'bin')
            const file = path.join(bin, name)
            if (!(await fs.lstat(bin)).isDirectory() || !(await fs.lstat(file)).isFile()) throw new Error()
            await fs.access(file, constants.X_OK)
            return file
        } catch {
            throw new Error('The bundled Leanidx engine is missing or inaccessible. Reinstall the extension or set leanidx.executable.')
        }
    }
    const folders = await Promise.all(roots.map(root => fs.realpath(root)))
    for (const dir of search.split(path.delimiter)) {
        if (!path.isAbsolute(dir)) continue
        try {
            const file = await fs.realpath(path.join(dir, name))
            if (folders.some(root => inside(root, file))) continue
            await fs.access(file, constants.X_OK)
            if ((await fs.stat(file)).isFile()) return file
        } catch { /* Ignore missing or inaccessible PATH entries. */ }
    }
    throw new Error('Install the Leanidx v0.4 CLI or set leanidx.executable to its absolute path in User Settings.')
}

function cliEnvironment() {
    return {...process.env, PYTHONSAFEPATH: '1', PYTHONPATH: '', HF_HUB_OFFLINE: '1',
        OMP_NUM_THREADS: '1', OPENBLAS_NUM_THREADS: '1'}
}

function hitDescription(hit) {
    const location = hit.module + ' · ' + hit.line
    if (!hit.private) return location
    return (hit.same_module === false ? 'Private · other module · ' : 'Private · ') + location
}

function validateHit(hit) {
    return hit && ['file', 'module', 'name', 'kind'].every(k => typeof hit[k] === 'string') &&
        hit.name.length > 0 && !/[\r\n\0]/.test(hit.name) &&
        (hit.private === undefined || typeof hit.private === 'boolean') &&
        (hit.same_module === undefined || (hit.private && typeof hit.same_module === 'boolean')) &&
        Number.isSafeInteger(hit.line) && hit.line > 0 && Number.isFinite(hit.score)
}

// Configuration writes and stop/start commands can replace a session before
// its child processes exit. Keep shutdown state outside the project map.
const stopping = new Map()

// A session owns at most one writer and one reader. Neither child runs in
// the project directory. User queries go to stdin, never the command line.
class Session {
    constructor(options, events) {
        this.options = options
        this.events = events
        this.children = new Set()
        this.pending = new Map()
        this.counter = 0
        this.closed = false
    }

    launch(args, line) {
        const {cwd, bin} = this.options
        const child = spawn(bin, args, {
            cwd, shell: false, windowsHide: true,
            env: {...cliEnvironment(), LEANIDX_DENSE_BACKEND: 'cpu'}
        })
        this.children.add(child)
        const fail = e => this.dispose(e)
        child.on('error', fail)
        child.stdin.on('error', fail)
        child.on('close', code => {
            this.children.delete(child)
            fail(new Error('Leanidx ' + args[0] + ' stopped (' + code + '). See Leanidx output.'))
        })
        createInterface({input: child.stderr}).on('line', text => this.events.log(text))
        createInterface({input: child.stdout}).on('line', text => {
            if (this.closed) return
            try {
                const data = JSON.parse(text)
                if (data.version !== 1 || typeof data.ok !== 'boolean') throw new Error()
                line(data)
            } catch {
                fail(new Error('Invalid Leanidx response. Check the CLI version and output.'))
            }
        })
        return child
    }

    start() {
        if (this.closed) return Promise.reject(new Error('Leanidx session stopped.'))
        if (this.ready) return this.ready
        const {root, index, external, includeDeps, bundle, toolchain, profile = DEFAULT_PROFILE, threads, ort, denseBackend} = this.options
        if (!external && profile.startsWith('hpsearch-')) {
            return Promise.reject(new Error('This dense profile is retired. Run Set Up Leanidx and select Enhanced or Standard.'))
        }
        const dense = !external && profile === 'hpsearch'
        const prior = !external && stopping.get(index)
        this.ready = Promise.resolve(prior).then(() => new Promise((resolve, reject) => {
            if (this.closed) return reject(new Error('Leanidx session stopped.'))
            this.rejectStart = reject
            if (external) return resolve()
            if (needsBundle(profile) && !bundle && !dense) {
                return reject(new Error('Set Leanidx › Premise Bundle to a trusted local bundle or select Standard.'))
            }
            const args = ['index', root, '--out', index, '--watch', '--stop-on-eof', '--json', '--offline',
                '--toolchain', (includeDeps && toolchain) || 'none', '--workers', '1']
            if (includeDeps) {
                args.push('--include-deps')
                if (this.options.pollDependencies) args.push('--poll-deps')
            }
            args.push('--premise-profile', profile)
            if (needsBundle(profile) && bundle) args.push('--premise-bundle', bundle)
            if (dense && threads > 1) args.push('--threads', String(threads))
            if (dense && ort) args.push('--ort-lib', ort)
            this.launch(args, data => {
                if (!data.ok || data.op !== 'index' || !data.generation) throw new Error()
                this.events.published(data)
                resolve()
            })
        })).then(() => {
            if (this.closed) throw new Error('Leanidx session stopped.')
            const args = ['serve', '--index', index, '--offline']
            if (threads > 1) args.push('--threads', String(threads))
            if ((denseBackend === 'metal' || denseBackend === 'cuda') && (external || dense)) {
                args.push('--dense-backend', denseBackend)
            }
            if (bundle && (external || dense)) args.push('--premise-bundle', bundle)
            if (ort && (external || dense)) args.push('--ort-lib', ort)
            this.reader = this.launch(args, data => {
                const req = this.pending.get(data.id)
                if (!req || req.op !== data.op) throw new Error()
                if (data.ok && (!data.generation || (data.op !== 'health' &&
                    (!Array.isArray(data.hits) || !data.hits.every(validateHit))))) throw new Error()
                this.pending.delete(data.id)
                clearTimeout(req.timer)
                if (data.ok) req.resolve(data)
                else req.reject(new Error(data.error?.message || 'Leanidx query failed.'))
            })
        })
        return this.ready
    }

    async request(query) {
        await this.start()
        if (this.closed) throw new Error('Leanidx session stopped.')
        const id = ++this.counter
        const line = JSON.stringify({...query, version: 1, id}) + '\n'
        if (Buffer.byteLength(line) > 1024 * 1024) throw new Error('Shorten the selection.')
        return new Promise((resolve, reject) => {
            const timer = setTimeout(() => this.dispose(new Error('Leanidx timed out. Retry the query.')), 120000)
            this.pending.set(id, {op: query.op, resolve, reject, timer})
            this.reader.stdin.write(line)
        })
    }

    dispose(error) {
        if (this.closed) return this.shutdown
        this.closed = true
        const {index, external} = this.options
        const children = [...this.children]
        this.shutdown = Promise.all(children.map(child =>
            new Promise(resolve => child.once('close', resolve))))
        // A replacement cancelled while waiting owns no children. It must
        // leave the original barrier intact for the next replacement.
        if (!external && children.length) {
            stopping.set(index, this.shutdown)
            this.shutdown.then(() => {
                if (stopping.get(index) === this.shutdown) stopping.delete(index)
            })
        }
        const reason = error || new Error('Leanidx session stopped.')
        this.rejectStart?.(reason)
        for (const req of this.pending.values()) {
            clearTimeout(req.timer)
            req.reject(reason)
        }
        this.pending.clear()
        for (const child of children) {
            child.stdin.end()
            // Let the watcher release its writer lock before forcing shutdown.
            // On Windows the immediate child may be a pip launcher.
            if (child.pid) {
                const timer = setTimeout(() => child.kill(), 3000)
                timer.unref()
                child.once('close', () => clearTimeout(timer))
            }
        }
        if (error) this.events.failed(error)
        return this.shutdown
    }
}

module.exports = {DEFAULT_PROFILE, modeName, needsBundle, Session, hitDescription, cliEnvironment, sourcePath, executable, toolchainPath}
