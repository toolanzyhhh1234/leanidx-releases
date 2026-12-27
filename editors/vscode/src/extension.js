'use strict'

const vscode = require('vscode')
const {window, workspace, commands} = vscode
const path = require('node:path')
const fs = require('node:fs/promises')
const {createHash} = require('node:crypto')
const {DEFAULT_PROFILE, modeName, needsBundle, Session, hitDescription, executable, sourcePath, toolchainPath} = require('./session')
const {setup, reuse} = require('./setup')
const {Target, tacticRange} = require('./target')
const {scope, leanGoal, premiseEditor} = require('./context')

function activate(context) {
    const log = window.createOutputChannel('Leanidx')
    const changes = new vscode.EventEmitter()
    const projects = new Map()
    let rows = [], last, sequence = 0, ticker, configuring = false

    function busy(message) {
        clearInterval(ticker)
        void commands.executeCommand('setContext', 'leanidx.busy', !!message)
        if (!message) return
        const start = Date.now()
        ticker = setInterval(() => {
            const seconds = Math.round((Date.now() - start) / 1000)
            view.message = message + '  ·  ' + seconds + ' s' +
                (seconds >= 5 ? '\nUse × to cancel and stop this project.' : '')
        }, 1000)
    }
    const view = window.createTreeView('leanidx.results', {
        showCollapseAll: false,
        treeDataProvider: {
            onDidChangeTreeData: changes.event,
            getParent: () => undefined,
            getChildren: () => rows,
            getTreeItem(item) {
                const {hit} = item
                const row = new vscode.TreeItem(hit.name)
                row.description = hitDescription(hit)
                const symbol = ['theorem', 'lemma'].includes(hit.kind) ? 'symbol-event' : 'symbol-method'
                row.iconPath = new vscode.ThemeIcon(hit.private ? 'lock' : symbol)
                row.contextValue = item.premise ? 'premise' : 'hit'
                row.command = {command: 'leanidx.open', title: 'Open Declaration', arguments: [item]}
                return row
            },
            async resolveTreeItem(row, {folder, hit, toolchain}, token) {
                const tip = new vscode.MarkdownString()
                tip.appendText(hit.name)
                tip.appendMarkdown('\n\n')
                if (hit.private) {
                    tip.appendText(hit.same_module === false
                        ? 'Private to ' + hit.module + '. This name cannot be used directly in the current module.'
                        : 'Private to ' + hit.module + '.')
                    tip.appendMarkdown('\n\n')
                }
                tip.appendText(hit.kind + ' · ' + hit.file + ':' + hit.line)
                try {
                    const file = await sourcePath(folder.uri.fsPath, hit.file, toolchain, hit.module)
                    const stat = await fs.stat(file)
                    if (!token.isCancellationRequested && stat.size <= 2 * 1024 * 1024) {
                        const doc = workspace.textDocuments.find(d => d.uri.fsPath === file)
                        const source = doc ? doc.getText() : await fs.readFile(file, 'utf8')
                        const lines = source.split(/\r?\n/, hit.line + 9).slice(hit.line - 1)
                        const preview = lines.join('\n').split(/:=|\n\s*\n/)[0].trim().slice(0, 1200)
                        if (preview) tip.appendCodeblock(preview, 'lean4')
                    }
                } catch { /* The index can refer to an unavailable dependency. */ }
                row.tooltip = tip
                return row
            }
        }
    })
    context.subscriptions.push(view, log, changes)
    const config = () => workspace.getConfiguration('leanidx')

    function show(items, message, description) {
        rows = items
        view.message = message
        view.description = description
        changes.fire()
        void commands.executeCommand('setContext', 'leanidx.hasQuery', !!last)
    }

    function stop(folder) {
        for (const [key, entry] of projects) {
            if (folder && key !== folder.uri.toString()) continue
            projects.delete(key)
            entry.session?.dispose()
        }
        if (!folder || last?.folder.uri.toString() === folder.uri.toString()) {
            sequence++
            last = undefined
            busy()
            show([], undefined, undefined)
        }
    }

    function report(error) {
        log.appendLine(String(error))
        void window.showErrorMessage(error.message, 'Show Output', 'Settings').then(action => {
            if (action === 'Show Output') log.show()
            if (action === 'Settings') void commands.executeCommand('workbench.action.openSettings', '@ext:toolanzyhhh1234.leanidx')
        })
    }

    async function project(folder) {
        if (!workspace.isTrusted) throw new Error('Trust this workspace before running Leanidx.')
        const key = folder.uri.toString()
        if (projects.has(key)) return projects.get(key).ready
        const entry = {}
        projects.set(key, entry)
        entry.ready = (async () => {
            const settings = config()
            const external = settings.get('indexDirectory')
            const profile = external ? 'baseline' : settings.get('managedProfile', DEFAULT_PROFILE)
            const bundle = external || needsBundle(profile) ? settings.get('premiseBundle') : undefined
            const ort = external || profile.startsWith('hpsearch') ? settings.get('ortLibrary') : undefined
            if (external && workspace.workspaceFolders.length !== 1) throw new Error('Open one folder to use a prebuilt index.')
            if ([external, bundle, ort].some(p => p && !path.isAbsolute(p))) throw new Error('Leanidx paths must be absolute.')
            const includeDeps = settings.get('includeDependencies')
            const toolchain = (external || includeDeps) ? await toolchainPath(settings.get('toolchainDirectory')) : undefined
            const bin = await executable(settings.get('executable'), workspace.workspaceFolders.map(f => f.uri.fsPath))
            const cwd = context.storageUri.fsPath
            const index = external || path.join(cwd, createHash('sha256').update(key).digest('hex'))
            await fs.mkdir(cwd, {recursive: true, mode: 0o700})
            if (projects.get(key) !== entry) throw new Error('Project was closed.')
            const session = new Session({
                bin, cwd, root: folder.uri.fsPath, external, index,
                pollDependencies: settings.get('pollDependencies', false),
                denseBackend: settings.get('denseBackend', 'cpu'),
                threads: settings.get('retrievalThreads'), includeDeps, toolchain, profile, bundle, ort
            }, {
                log: line => log.appendLine('[' + folder.name + '] ' + line),
                failed: error => {
                    projects.delete(key)
                    log.appendLine(String(error))
                    if (last?.folder === folder && last.done) show([], error.message, folder.name)
                },
                published: info => {
                    log.appendLine(folder.name + ' · ' + info.n + ' declarations · ' + info.generation)
                    if (!entry.generation) {
                        session.packReuse = reuse(info)
                        if (session.packReuse) log.appendLine(folder.name + ' · ' + session.packReuse)
                    }
                    entry.generation = info.generation
                    if (last?.folder === folder && last.done && last.generation !== info.generation) {
                        if (last.query.op === 'search') void run(last, false).catch(report)
                        else show([], 'Index updated. Find premises again for the current goal.', folder.name)
                    }
                }
            })
            entry.session = session
            await session.start()
            return session
        })()
        try { return await entry.ready }
        catch (error) {
            if (projects.get(key) === entry) projects.delete(key)
            entry.session?.dispose()
            throw error
        }
    }

    async function run(input, focus = true) {
        const {folder, query} = input
        const id = ++sequence
        last = {...input, done: false}
        const loading = 'Preparing the local index…'
        busy(config().get('includeDependencies') && !config().get('indexDirectory')
            ? 'Indexing saved Lean files and Lake dependencies. The first build can take several minutes.'
            : loading)
        show([], loading, folder.name)
        try {
            if (focus) await commands.executeCommand('leanidx.results.focus')
            if (id !== sequence) return
            const client = await project(folder)
            if (id !== sequence) return
            const status = query.op === 'search' ? 'Searching declarations…' : 'Ranking premises…'
            busy(status)
            show([], status, folder.name)
            const before = projects.get(folder.uri.toString())?.generation
            const result = await client.request(config().get('excludePrivate') ? {...query, exclude_private: true} : query)
            if (id !== sequence) return
            const published = projects.get(folder.uri.toString())?.generation
            if (before !== published && result.generation !== published) {
                if (query.op === 'search') return run(input, false)
                show([], 'Index changed during retrieval. Find premises again.', folder.name)
                return
            }
            busy()
            last.done = true
            last.generation = result.generation
            const items = result.hits.map(hit => ({hit, folder, premise: query.op === 'premises', toolchain: client.options.toolchain}))
            const summary = (query.query || query.state.split('⊢').pop()).replace(/\s+/g, ' ').trim()
            const title = query.op === 'search' ? 'Search' : 'Goal'
            const label = title + '  ·  ' + (summary.length > 100 ? summary.slice(0, 99) + '…' : summary)
            if (client.packReuse && !client.packShown) {
                void window.showInformationMessage(client.packReuse)
                client.packShown = true
            }
            show(items, items.length ? label : label + '\nNo matching declarations in scope.',
                folder.name + ' · ' + items.length)
            log.appendLine(query.op + ' · ' + result.ms + ' ms · ' + result.generation)
            if (focus && items.length) {
                await view.reveal(items[0], {focus: true, select: true})
            }
            return result
        } catch (error) {
            if (id !== sequence) return
            show([], error.message, folder.name)
            throw error
        } finally {
            if (id === sequence) busy()
        }
    }

    async function folderFor(editor) {
        const folders = workspace.workspaceFolders
        if (!folders?.length) throw new Error('Open a Lean project folder first.')
        const active = editor && workspace.getWorkspaceFolder(editor.document.uri)
        const folder = active || (folders.length === 1 ? folders[0] : await window.showWorkspaceFolderPick())
        if (folder && folder.uri.scheme !== 'file') throw new Error('Open a filesystem workspace.')
        return folder
    }

    async function search() {
        const editor = window.activeTextEditor
        const folder = await folderFor(editor)
        if (!folder) return
        const selected = editor?.document.getText(editor.selection).trim()
        const query = await window.showInputBox({
            title: 'Search Lean declarations', prompt: 'Name, notation or description',
            placeHolder: 'Nat.add_comm   ·   a + b = b + a', value: selected?.replace(/\s+/g, ' ') || ''
        })
        if (query?.trim()) return run({folder, target: new Target(editor), query: {op: 'search', query: query.trim(), k: config().get('resultLimit')}})
    }

    const getPremiseEditor = premiseEditor(vscode, context.subscriptions)
    async function premises() {
        const editor = await getPremiseEditor()
        if (!editor) return
        const doc = editor.document
        const folder = workspace.getWorkspaceFolder(doc.uri)
        const version = doc.version
        const selection = editor.selection
        // Inside a placeholder Lean can report the state after it closed the goal.
        const position = selection.isEmpty && tacticRange(doc, selection)?.start
        const state = doc.getText(selection).trim() ||
            await leanGoal(vscode, editor, position || selection.active, version) ||
            await window.showInputBox({title: 'Find premises', prompt: 'Enter a goal, or select a proof state in the editor.',
                placeHolder: '⊢ a + b = b + a'})
        if (!state?.trim()) return
        if (version !== doc.version || window.activeTextEditor !== editor || !selection.isEqual(editor.selection) ||
            !folder || workspace.getWorkspaceFolder(doc.uri) !== folder) throw new Error('Editor changed. Try again.')
        const where = scope(path.relative(folder.uri.fsPath, doc.uri.fsPath), doc.getText(), selection.start.line)
        return run({folder, target: new Target(editor), query: {op: 'premises', state: state.trim(), ...where, k: config().get('resultLimit')}})
    }

    function checkRow(item = view.selection[0]) {
        if (!rows.includes(item)) throw new Error('Refresh results first.')
        return item.hit
    }

    async function insert(item = view.selection[0], apply = false) {
        const hit = checkRow(item)
        const {editor, selection} = await last.target.restore(window, workspace, item.folder, apply)
        checkRow(item)
        const range = apply ? tacticRange(editor.document, selection) : selection
        if (!range || (apply && !item.premise)) {
            throw new Error('Place the cursor on a standalone sorry, admit or blank tactic line.')
        }
        const text = apply ? 'apply ' + hit.name : hit.name
        if (!await editor.edit(edit => edit.replace(range, text))) throw new Error('Insertion failed.')
    }

    async function start(folder) {
        return window.withProgress({location: vscode.ProgressLocation.Notification, title: 'Leanidx · ' + folder.name,
            cancellable: true}, async (_, token) => {
            token.onCancellationRequested(() => stop(folder))
            try {
                const session = await project(folder)
                const health = await session.request({op: 'health'})
                const pack = session.packReuse ? ' · ' + session.packReuse : ''
                session.packShown = true
                void window.showInformationMessage('Leanidx ready · ' + health.declarations + ' declarations · ' + modeName(health.profile) + pack)
                return health
            } catch (error) {
                if (!token.isCancellationRequested) throw error
            }
        })
    }

    async function configure(installFirst) {
        if (configuring) return
        configuring = true
        try {
            const folder = await folderFor(window.activeTextEditor)
            if (folder && await setup(vscode, folder, context.storageUri.fsPath, log, {installFirst})) return start(folder)
        } finally { configuring = false }
    }

    const handlers = {
        search, premises,
        refresh: async () => {
            const input = last
            if (input?.query.op !== 'premises') return input && run(input)
            await input.target.restore(window, workspace, input.folder)
            if (input === last) return premises()
        },
        log: () => log.show(),
        setup: () => configure(false),
        installMathlib: () => configure(true),
        start: async () => {
            const folder = await folderFor(window.activeTextEditor)
            if (folder) return start(folder)
        },
        cancel: () => { if (last && !last.done) stop(last.folder) },
        stop: async () => {
            const folder = await folderFor(window.activeTextEditor)
            if (folder) stop(folder)
        },
        open: async item => {
            const hit = checkRow(item)
            const file = await sourcePath(item.folder.uri.fsPath, hit.file, item.toolchain, hit.module)
            const document = await workspace.openTextDocument(vscode.Uri.file(file))
            if (hit.line > document.lineCount) throw new Error('Source changed. Refresh results first.')
            checkRow(item)
            const editor = window.activeTextEditor
            // Keep a preview tab containing the original proof from being evicted.
            if (editor && editor.document === last.target.document &&
                window.tabGroups.activeTabGroup.activeTab?.isPreview) {
                await commands.executeCommand('workbench.action.keepEditor')
                checkRow(item)
            }
            last.target.inspect(editor, document)
            const pos = new vscode.Position(hit.line - 1, 0)
            await window.showTextDocument(document, {selection: new vscode.Range(pos, pos), preview: true})
        },
        copy: item => vscode.env.clipboard.writeText(checkRow(item).name),
        insert: item => insert(item),
        apply: item => insert(item, true)
    }
    for (const [name, handler] of Object.entries(handlers)) {
        context.subscriptions.push(commands.registerCommand('leanidx.' + name, async (...args) => {
            try { return await handler(...args) } catch (error) { report(error) }
        }))
    }
    context.subscriptions.push(workspace.onDidChangeWorkspaceFolders(e => e.removed.forEach(stop)),
        workspace.onDidChangeConfiguration(e => { if (e.affectsConfiguration('leanidx')) stop() }),
        {dispose() { sequence++; clearInterval(ticker); for (const entry of projects.values()) entry.session?.dispose(); projects.clear() }})
}

module.exports = {activate}
