'use strict'

const {createInterface} = require('node:readline')
const {execFile} = require('node:child_process')
const {promisify} = require('node:util')
const fs = require('node:fs/promises')
const path = require('node:path')
const {discover} = require('./catalog')
const {installPack} = require('./packs')
const {DEFAULT_PROFILE, modeName, needsBundle, cliEnvironment, executable} = require('./session')

class UnsupportedCli extends Error {}

async function inspect({bin, cwd, root, profile = DEFAULT_PROFILE, bundle, ort}, signal) {
    const args = ['setup', '--json', '--offline', '--premise-profile', profile]
    if (root) args.push('--repo', root)
    if (bundle) args.push('--premise-bundle', bundle)
    if (ort) args.push('--ort-lib', ort)
    let output
    try {
        output = await promisify(execFile)(bin, args, {cwd, env: cliEnvironment(), windowsHide: true,
            signal, timeout: root ? 600000 : 90000, maxBuffer: 65536})
    } catch (error) {
        if (signal?.aborted) return
        if (error.killed && root) {
            throw new Error('Mathlib comparison timed out. You can skip it and let indexing check the sources.')
        }
        if (error.killed) throw new Error('Leanidx setup timed out. Check the CLI and model paths.')
        if (!error.stdout) {
            if (needsBundle(profile)) throw new Error('Could not test the selected model and runtime. Check both paths.')
            throw new UnsupportedCli('Setup requires the Leanidx v0.4 native executable.')
        }
        output = error
    }
    let data
    try { data = JSON.parse(output.stdout) } catch { /* Check the protocol below. */ }
    if (data?.version !== 1 || data.op !== 'setup') throw new Error('Unexpected Leanidx setup response.')
    if (!data.ok && profile === DEFAULT_PROFILE && !bundle && data.error?.message?.includes('--premise-bundle')) {
        throw new UnsupportedCli('Standard requires the Leanidx v0.4 native executable.')
    }
    if (!data.ok) throw new Error('Leanidx setup failed. ' + (data.error?.message || 'Check the selected paths.'))
    if (output instanceof Error || data.profile !== profile || !data.mathlib) throw new Error('Invalid Leanidx setup report.')
    if (profile === 'hpsearch' && data.encoder_revision !== 'afdd9683ab7bf64360b0ba82671e73221c3d4e66') {
        throw new UnsupportedCli('Enhanced requires the Leanidx v0.4 native executable and the matching Enhanced bundle.')
    }
    return data
}

// Installation is the only setup action allowed to download. The CLI owns
// the artifact pins, cache, extraction, inference smoke test and activation.
function installEnhanced({bin, cwd, local, reuse}, progress, token) {
    const args = ['install', 'enhanced', '--json', '--stop-on-eof']
    if (local) args.push('--from', local)
    if (local || reuse) args.push('--offline')
    return new Promise((resolve, reject) => {
        if (token.isCancellationRequested) return resolve(false)
        const child = execFile(bin, args, {cwd, env: cliEnvironment(), windowsHide: true,
            timeout: 1200000, maxBuffer: 65536}, (error, stdout) => {
            listener.dispose()
            if (token.isCancellationRequested) return resolve(false)
            let data
            try { data = JSON.parse(stdout) } catch { /* No protocol response. */ }
            if (error || data?.version !== 1 || data.op !== 'install' || !data.ok || !data.enhanced?.installed) {
                const reason = data?.error?.message || 'Check your connection, free disk space and CLI version.'
                return reject(new Error('Enhanced setup failed. ' + reason + ' Your current mode is unchanged.'))
            }
            resolve(true)
        })
        const listener = token.onCancellationRequested(() => child.stdin.end())
        createInterface({input: child.stderr}).on('line', line => {
            const match = /^(.*) (\d+)%$/.exec(line)
            if (match) progress.report({message: (match[1].endsWith('.whl') ? 'ONNX Runtime' : 'Enhanced model') + ' · ' + match[2] + '%'})
            else if (line.startsWith('Testing ')) progress.report({message: line})
        })
    })
}

async function chooseEnhanced(vscode, info, bin, cwd, install) {
    const {window} = vscode
    const size = Math.ceil(info.bytes / 1048576)
    const options = [info.damaged
        ? {label: 'Enhanced needs repair', repair: true,
            detail: [info.problem, 'For missing or corrupt files, close Enhanced sessions and run leanidx uninstall enhanced before reinstalling.'].filter(Boolean).join(' ')}
        : info.installed
        ? {label: 'Use installed Enhanced', detail: 'Check both encoders offline. No downloads.', reuse: true}
        : {label: 'Download and enable Enhanced', description: size + ' MiB',
            detail: 'Model from Hugging Face · ONNX Runtime CPU from PyPI · No Python needed.'}]
    if (!info.installed && !info.damaged) options.push({label: 'Install from a local folder',
        detail: 'Use a downloaded model ZIP and runtime wheel offline.', local: true})
    options.push({label: 'Use custom paths', detail: 'Select an extracted model and a trusted ONNX Runtime library.', manual: true})
    const choice = await window.showQuickPick(options, {
        title: 'Enhanced · Optional local installation', ignoreFocusOut: true,
        placeHolder: 'Managed files are shared by projects on this host. Esc cancels.'})
    if (choice?.repair) {
        void window.showInformationMessage(choice.detail)
        return
    }
    if (!choice || choice.manual) return choice
    let local
    if (choice.local) {
        local = await window.showInputBox({title: 'Enhanced archives · Absolute folder on this host',
            prompt: 'Folder containing ' + info.model_file + ' and ' + info.runtime_file, ignoreFocusOut: true,
            validateInput: input => path.isAbsolute(input) ? undefined : 'Enter an absolute path.'})
        if (!local) return
    }
    const ok = await window.withProgress({location: vscode.ProgressLocation.Notification,
        title: choice.reuse ? 'Leanidx · Checking Enhanced' : 'Leanidx · Installing Enhanced', cancellable: true},
        (progress, token) => install({bin, cwd, local, reuse: choice.reuse}, progress, token))
    if (ok) return choice
}

function summary(packs, includeDeps) {
    if (!includeDeps) return 'Mathlib disabled · Enable Include Dependencies to use packs'
    if (!packs.available) return 'Mathlib cache unavailable · Check private cache permissions'
    const skipped = packs.skipped ? ' · ' + packs.skipped + ' unreadable' : ''
    if (!packs.sparse && !packs.dense) return 'No Mathlib packs detected · Local indexing available' + skipped
    return 'Mathlib packs · ' + packs.sparse + ' sparse · ' + packs.dense + ' dense' + skipped
}

function reuse(info) {
    const parts = []
    if (info.seeded_links > 0) parts.push(info.seeded_links + ' files with proof links')
    if (info.reused_pack_vectors > 0) parts.push(info.reused_pack_vectors + ' vectors')
    return parts.length ? 'Mathlib pack reused · ' + parts.join(' · ') : ''
}

async function pathInput(window, title, prompt, value = '', directory = false) {
    return window.showInputBox({title, prompt, value, ignoreFocusOut: true,
        placeHolder: 'Absolute path on the workspace host',
        async validateInput(input) {
            if (!path.isAbsolute(input)) return 'Enter an absolute path.'
            const stat = await fs.stat(input).catch(() => undefined)
            if (directory) {
                if (!stat?.isDirectory()) return 'Choose a local bundle directory.'
                if (!(await fs.stat(path.join(input, 'manifest.json')).catch(() => undefined))?.isFile()) {
                    return 'The directory must contain manifest.json.'
                }
            } else if (!stat?.isFile()) return 'File not found on this host.'
        }})
}

// Stage all choices in memory. Write the profile last, and restore previous
// user values on failure, including previously unset keys.
async function save(settings, target, values) {
    const changed = []
    try {
        for (const [key, value] of Object.entries(values)) {
            if (value === undefined || value === settings.get(key)) continue
            const previous = settings.inspect(key)?.globalValue
            await settings.update(key, value, target)
            changed.unshift([key, previous])
        }
    } catch (error) {
        for (const [key, value] of changed) await settings.update(key, value, target)
        throw error
    }
}

async function setup(vscode, folder, cwd, log, {probe = inspect, install = installEnhanced, installFirst = false, deferComparison = process.platform === 'win32'} = {}) {
    const {window, workspace} = vscode
    if (!workspace.isTrusted) throw new Error('Trust this workspace before running Leanidx.')
    const settings = workspace.getConfiguration('leanidx')
    if (settings.get('indexDirectory')) {
        throw new Error('A prebuilt index controls the retrieval mode. Clear Index Directory to set up managed indexing.')
    }
    const includeDeps = settings.get('includeDependencies')
    const root = includeDeps ? folder.uri.fsPath : undefined
    const changes = {}
    let bin
    try {
        bin = await executable(settings.get('executable'), workspace.workspaceFolders.map(f => f.uri.fsPath))
        if (!(await fs.stat(bin)).isFile()) throw new Error()
    } catch {
        bin = await pathInput(window, 'Locate Leanidx', 'Enter the path to a trusted Leanidx v0.4 executable (leanidx or leanidx.exe). It will run now.')
        if (!bin) return
        changes.executable = bin
    }
    await fs.mkdir(cwd, {recursive: true, mode: 0o700})
    const check = (title, options = {}) => window.withProgress({
        location: vscode.ProgressLocation.Notification, title, cancellable: true
    }, async (_, token) => {
        const controller = new AbortController()
        const cancel = token.onCancellationRequested(() => controller.abort())
        try {
            const result = await probe({bin, cwd, ...options}, controller.signal)
            if (!token.isCancellationRequested) return result
        } finally { cancel.dispose() }
    })
    // Cold file opens on Windows can dominate setup. A catalog-only check
    // still discovers installed packs. The writer verifies reuse independently.
    const detect = () => check('Leanidx · Checking local Mathlib packs', {root: deferComparison ? undefined : root})
    let report
    try { report = await detect() } catch (error) {
        if (!(error instanceof UnsupportedCli) || changes.executable) throw error
        bin = await pathInput(window, 'Update Leanidx CLI',
            'Setup needs a newer CLI. Enter the path to a trusted Leanidx v0.4 executable to run now.')
        if (!bin) return
        changes.executable = bin
        report = await detect()
    }
    if (!report) return
    const discovery = await discover(root, settings)
    let picked = installFirst ? {install: true} : undefined
    do {
        if (picked?.install) {
            if (!await installPack(vscode, {bin, cwd, discovery}, log)) return
            report = await detect()
            if (!report) return
        }
        if (picked?.compare) {
            report = await check('Leanidx · Comparing installed packs with Lake sources', {root})
            if (!report) return
        }
        const packs = report.mathlib
        const hint = (description, matches) => '· ' + description +
            (includeDeps && matches > 0 ? ' · Matching Mathlib sources' : '')
        picked = await window.showQuickPick([
            {label: modeName(DEFAULT_PROFILE), description: hint('Recommended', packs.sparse_matches),
                detail: 'Matches symbols, structure and proof citations. No downloads.', profile: DEFAULT_PROFILE},
            {label: modeName('hpsearch'), description: hint('Higher accuracy', packs.dense_matches),
                detail: report.enhanced?.damaged ? 'Managed Enhanced needs repair. Select for instructions or custom paths.'
                    : report.enhanced?.installed ? 'Semantic matching · Enhanced installed on this host.'
                    : report.enhanced ? 'Semantic matching · Optional download (' + Math.ceil(report.enhanced.bytes / 1048576) + ' MiB).'
                    : 'Adds semantic matching. Requires a 115 MiB model bundle and ONNX Runtime CPU.', profile: 'hpsearch'},
            {label: modeName('baseline'), description: hint('Model-free', packs.sparse_matches),
                detail: 'Uses keywords and proof citations without a trained model.', profile: 'baseline'},
            ...(root && !packs.compared && (packs.sparse || packs.dense) ? [
                {label: '$(checklist) Check Mathlib Compatibility', compare: true,
                    detail: 'Optional. Read local Lake sources now. Indexing also checks compatibility.'}
            ] : []),
            {label: '$(package) Install Mathlib Pack', detail: discovery.hint, install: true}
        ], {title: summary(packs, includeDeps),
            placeHolder: 'Choose a mode for ' + folder.name + ' · Current mode is ' + modeName(settings.get('managedProfile')),
            ignoreFocusOut: true})
    } while (picked?.install || picked?.compare)
    if (!picked) return
    const {profile, label} = picked
    if (!profile) return
    let managed = false
    if (profile === 'hpsearch' && report.enhanced) {
        const choice = await chooseEnhanced(vscode, report.enhanced, bin, cwd, install)
        if (!choice) return
        managed = !choice.manual
    }
    if (managed) {
        // Empty paths select the versioned, verified host cache. Never persist
        // its DLL path as a trusted manual override.
        changes.premiseBundle = ''
        changes.ortLibrary = ''
    } else if (needsBundle(profile)) {
        const bundle = await pathInput(window, 'Premise bundle · ' + label,
            'Choose a trusted local export. No files will be downloaded.', settings.get('premiseBundle'), true)
        if (!bundle) return
        changes.premiseBundle = bundle
        let ort
        if (profile === 'hpsearch') {
            ort = await pathInput(window, 'ONNX Runtime CPU',
                'Choose a trusted shared library (.so, .dll or .dylib). It will be loaded to test both encoders.',
                settings.get('ortLibrary') || process.env.LEANIDX_ORT_LIB)
            if (!ort) return
            changes.ortLibrary = ort
        }
        // The inventory already contains both source match counts. Test the
        // selected model without reading the same project a second time.
        if (!await check('Leanidx · Testing ' + label, {profile, bundle, ort})) return
    }
    changes.managedProfile = profile
    const packs = report.mathlib
    const compatible = profile === 'hpsearch' ? packs.dense_matches : packs.sparse_matches
    const note = !includeDeps ? 'Dependency indexing is disabled.' : !packs.available
        ? 'Mathlib cache unavailable.' : !packs.compared && (packs.sparse || packs.dense)
        ? 'Indexing will check Mathlib compatibility.' : compatible
        ? 'Compatible Mathlib pack detected.' : 'No exact Mathlib pack match. Local indexing is available.'
    const action = await window.showQuickPick([
        {label: 'Save settings', detail: 'Use this mode on this host. Index on the first query.'},
        {label: 'Save and start indexing', detail: 'Start the local watcher for ' + folder.name + '.', start: true}
    ], {title: label + ' · ' + note, placeHolder: 'Applies to all managed projects on this host. Esc cancels.'})
    if (!action) return
    await save(settings, vscode.ConfigurationTarget.Global, changes)
    log.appendLine(folder.name + ' · ' + label + ' · ' + note)
    if (action.start) return true
    void window.showInformationMessage('Leanidx · Saved ' + label + '. ' + note)
}

module.exports = {installEnhanced, inspect, summary, reuse, save, setup}
