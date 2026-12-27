'use strict'

const {execFile} = require('node:child_process')
const fs = require('node:fs/promises')
const path = require('node:path')
const {promisify} = require('node:util')
const {cliEnvironment} = require('./session')
const {catalog} = require('./catalog')
const {download} = require('./download')

function digest(value) {
    const sha = value?.trim().toLowerCase()
    if (/^[0-9a-f]{64}$/.test(sha)) return sha
}

async function install({bin, cwd}, file, sha, log, execute = promisify(execFile)) {
    if (!path.isAbsolute(file) || !sha || digest(sha) !== sha) throw new Error('Expected an absolute path and trusted SHA-256.')
    let output
    try {
        output = await execute(bin, ['install-mathlib', file, '--sha256', sha, '--offline', '--json'],
            {cwd, env: cliEnvironment(), windowsHide: true, maxBuffer: 65536})
    } catch (error) {
        const detail = error.stderr || error.code || 'CLI unavailable'
        log.appendLine('Mathlib installer · ' + detail)
        if (/expected private cache directory/i.test(detail)) {
            throw new Error('Mathlib needs a private cache. Set LEANIDX_CACHE_DIR to a directory you own with mode 0700 on the workspace host. On WSL2, use your Linux home directory. Restart the extension host after changing its environment.')
        }
        if (/SHA-256 mismatch/i.test(detail)) {
            throw new Error('Mathlib pack rejected. Its SHA-256 differs from the trusted checksum. Check the archive and its source.')
        }
        if (/No space left|disk (?:is )?full|os error 112/i.test(detail)) {
            throw new Error('Insufficient space for Mathlib. Free space on the cache drive and retry.')
        }
        throw new Error('Mathlib installation failed. Check the ZIP, cache permissions and Leanidx output.')
    }
    let report
    try { report = JSON.parse(output.stdout) } catch { /* Check the receipt below. */ }
    if (report?.version !== 1 || report.op !== 'install-mathlib' || report.ok !== true ||
        report.sha256 !== sha || !['leanidx-mathlib-1', 'leanidx-mathlib-hp-1'].includes(report.pack) ||
        !/^[0-9a-f]{40}$/.test(report.revision) || !Number.isSafeInteger(report.declarations) || report.declarations < 0) {
        throw new Error('Cannot confirm installation. Run Set Up Leanidx to check the cache.')
    }
    return report
}

async function chooseLocal(window) {
    const [uri] = await window.showOpenDialog({
        title: 'Choose a local Mathlib pack', openLabel: 'Select pack',
        canSelectFiles: true, canSelectFolders: false, canSelectMany: false,
        filters: {'Mathlib pack': ['zip']}
    }) || []
    if (!uri) return
    if (uri.scheme !== 'file') throw new Error('Choose a regular ZIP file on the workspace host.')
    return uri.fsPath
}

async function confirmLocal(window, file) {
    if (!path.isAbsolute(file) || !/\.zip$/i.test(file) ||
        /[\r\n\u202a-\u202e\u2066-\u2069]/.test(file)) {
        throw new Error('Choose a regular ZIP file on the workspace host.')
    }
    const stat = await fs.lstat(file).catch(() => undefined)
    if (!stat?.isFile()) throw new Error('Choose a regular ZIP file on the workspace host.')
    if (stat.size > 2 ** 30) throw new Error('Mathlib packs must be at most 1 GiB.')
    const pin = catalog.find(pack => pack.file === path.basename(file).toLowerCase())?.sha
    const sha = pin || digest(await window.showInputBox({
        title: 'Verify Mathlib pack · ' + path.basename(file),
        prompt: 'Paste the SHA-256 from a trusted distributor. Never use a hash calculated from this download alone.',
        placeHolder: '64 hexadecimal characters', ignoreFocusOut: true,
        validateInput: input => digest(input) ? undefined : 'Enter exactly 64 hexadecimal characters.'
    }))
    if (!sha) return
    const action = 'Verify and Install'
    const source = pin ? 'Checksum pinned by Leanidx' : 'Checksum you supplied'
    const choice = await window.showInformationMessage('Install this Mathlib pack?', {modal: true,
        detail: [file, source + '\n' + sha,
            'All projects on this host can reuse your private cache. Allow about 1 GB plus temporary space for a full pack. Installation cannot be cancelled once started.'].join('\n\n')
    }, action)
    if (choice === action) return sha
}

async function fromMirror(vscode, selection, cwd, verify, transfer) {
    const tmp = await fs.mkdtemp(path.join(cwd, 'mathlib-'))
    const file = path.join(tmp, selection.pack.file)
    try {
        const ready = await vscode.window.withProgress({location: vscode.ProgressLocation.Notification,
            title: 'Downloading ' + selection.pack.file, cancellable: true}, async (progress, token) => {
            const controller = new AbortController()
            const cancel = token.onCancellationRequested(() => controller.abort())
            try {
                if (token.isCancellationRequested) return
                await transfer(selection, file, progress, controller.signal)
                return !token.isCancellationRequested && !controller.signal.aborted
            } finally { cancel.dispose() }
        })
        if (ready) return await verify(file, selection.pack.sha)
    } finally {
        await fs.rm(tmp, {recursive: true, force: true, maxRetries: 3})
    }
}

async function installPack(vscode, options, log, run = install, transfer = download) {
    const {window, workspace} = vscode
    if (!workspace.isTrusted) throw new Error('Trust this workspace before installing a Mathlib pack.')
    const {choices, hint} = options.discovery || {}
    let selected
    if (choices) {
        selected = await window.showQuickPick([
            {label: 'Choose a local ZIP…', detail: 'Verify an archive from a trusted distributor.'},
            ...choices,
            {label: 'Configure Mathlib Pack Source…', detail: 'Choose a local folder or private HTTPS mirror in User Settings.', configure: true}
        ], {title: hint, ignoreFocusOut: true,
            placeHolder: 'Install in your private cache for all projects. Allow 1 GB plus temporary space.'})
        if (!selected) return
        if (selected.configure) {
            await vscode.commands.executeCommand('workbench.action.openSettings', '@id:leanidx.mathlibPackSource')
            return
        }
    }
    // Interrupting the CLI during publication can strand temporary files.
    // Finish the cancellable download before starting native verification.
    const verify = (file, sha) => window.withProgress({location: vscode.ProgressLocation.Notification,
        title: 'Leanidx · Verifying and installing Mathlib', cancellable: false},
    () => run(options, file, sha, log))
    let report
    if (selected?.url) {
        report = await fromMirror(vscode, selected, options.cwd, verify, transfer)
    } else {
        const file = selected?.file || await chooseLocal(window)
        if (!file) return
        const sha = await confirmLocal(window, file)
        if (sha) report = await verify(file, sha)
    }
    if (!report) return
    const kind = report.pack === 'leanidx-mathlib-hp-1' ? 'dense' : 'sparse'
    const message = 'Installed ' + kind + ' Mathlib pack · ' + report.revision.slice(0, 8) +
        ' · ' + report.declarations.toLocaleString() + ' declarations'
    log.appendLine(message)
    void window.showInformationMessage(message)
    return report
}

module.exports = {digest, install, installPack}
