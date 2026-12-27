'use strict'

// Preserve line numbers while ignoring nested comments and quoted strings.
function codeLines(text) {
    let depth = 0, string = false
    return text.split(/\r?\n/).map(line => {
        let result = ''
        for (let i = 0; i < line.length; ++i) {
            const pair = line.slice(i, i + 2)
            if (string) {
                if (line[i] === '\\') i++
                else if (line[i] === '"') string = false
            } else if (pair === '/-') {
                depth++
                result += ' '
                i++
            } else if (depth) {
                if (pair === '-/') { depth--; i++ }
            } else if (pair === '--') break
            else if (line[i] === '"') { string = true; result += ' ' }
            else result += line[i]
        }
        return result.trim()
    })
}

function scope(file, text, cursorLine) {
    file = file.replaceAll('\\', '/').replace(/^(?:\.lake\/packages|lake-packages)\/[^/]+\//, '')
    const lines = codeLines(text)
    const stack = []
    let current, firstAttribute
    for (let i = 0; i <= cursorLine && i < lines.length; ++i) {
        const s = lines[i]
        if (!s) continue
        const frame = /^(namespace|(?:noncomputable\s+)?section|end)\b\s*(\S*)/.exec(s)
        if (frame) {
            current = firstAttribute = undefined
            if (frame[1] === 'end') stack.pop()
            else stack.push(frame[1] === 'namespace' ? frame[2] : '')
            continue
        }
        if (s.startsWith('@[')) firstAttribute ??= i
        const head = s.replace(/^(?:@\[[^\]]*\]\s*)+/, '')
        if (!head) continue
        const decl = /^(?:(?:private|protected|noncomputable|partial|unsafe|nonrec|scoped|local|public)\s+)*(theorem|lemma|def|abbrev|instance|structure|class|inductive|axiom|opaque|example)\b\s*([^\s:({\[]*)/.exec(head)
        if (decl) {
            const name = decl[1] === 'example' ? '' : decl[2]
            const thm = !name ? '' : name.startsWith('_root_.') ? name.slice(7) :
                [...stack, name].filter(Boolean).join('.')
            current = {line: (firstAttribute ?? i) + 1, thm}
        }
        firstAttribute = undefined
    }
    return {file, ...(current || {line: cursorLine + 1})}
}

// InfoView is a webview. When it has focus VS Code has no active text editor.
// Restore the proof in its own group so live goals, previews and edits all use
// the same editor, including when one document is open in two splits.
function premiseEditor({window, workspace}, subscriptions) {
    const eligible = ({document: doc}) => !doc.isClosed && doc.uri.scheme === 'file' &&
        doc.fileName.endsWith('.lean') && workspace.getWorkspaceFolder(doc.uri)
    let recent
    function remember(editor) {
        if (editor && eligible(editor)) recent = editor
    }
    remember(window.activeTextEditor)
    subscriptions.push(window.onDidChangeActiveTextEditor(remember))

    return async () => {
        const active = window.activeTextEditor
        const visible = active ? [active].filter(eligible) : window.visibleTextEditors.filter(eligible)
        let editor = visible.includes(recent) ? recent : visible[0]
        if (!editor) throw new Error('Open a .lean file inside a project folder.')
        if (active) return active
        if (visible.length > 1 && editor !== recent) {
            const choice = await window.showQuickPick(visible.map(e => ({
                label: workspace.asRelativePath(e.document.uri, true),
                description: 'Column ' + e.viewColumn, editor: e
            })), {title: 'Choose a Lean proof for premise search'})
            if (!choice) return
            editor = choice.editor
            if (window.activeTextEditor || !window.visibleTextEditors.includes(editor) || !eligible(editor)) {
                throw new Error('Editor changed. Try again.')
            }
        }
        const {document, selection, viewColumn} = editor
        const version = document.version
        const shown = await window.showTextDocument(document, {viewColumn})
        if (shown !== editor || window.activeTextEditor !== editor || !eligible(editor) ||
            document.version !== version || !selection.isEqual(editor.selection)) {
            throw new Error('Editor changed. Try again.')
        }
        return editor
    }
}

async function leanGoal(vscode, editor, position, version, timeout = 2500) {
    const ext = vscode.extensions.getExtension('leanprover.lean4')
    if (!ext?.isActive) return
    let timer
    const goal = async () => {
        const features = await ext.exports?.lean4EnabledFeatures
        if (vscode.window.activeTextEditor !== editor || editor.document.version !== version) return
        const client = features?.clientProvider?.getActiveClient?.()
        if (!client?.sendRequest) return
        const reply = await client.sendRequest('$/lean/plainGoal', {
            textDocument: {uri: editor.document.uri.toString()},
            position: {line: position.line, character: position.character}
        })
        const first = reply?.goals?.[0]
        if (typeof first === 'string') return first.trim()
    }
    try {
        return await Promise.race([goal(), new Promise(resolve => { timer = setTimeout(resolve, timeout) })])
    } catch {
        // An absent or restarting Lean server falls back to manual input.
    } finally { clearTimeout(timer) }
}

module.exports = {scope, leanGoal, premiseEditor}
