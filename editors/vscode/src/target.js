'use strict'

// A result can open a different file, or jump within the proof file itself.
// Keep the selection from immediately before the first jump across previews.
class Target {
    constructor(editor) {
        this.document = editor?.document
        this.queryVersion = this.document?.version
    }

    inspect(editor, source) {
        if (editor && editor.document === this.document && this.preview !== this.document) {
            this.saved = {selection: editor.selection, version: this.document.version, viewColumn: editor.viewColumn}
        }
        this.preview = source
    }

    async restore(window, workspace, folder, requireOriginalVersion = false) {
        const doc = this.document
        const active = window.activeTextEditor
        if (!active || !doc || doc.isClosed || doc.uri.scheme !== 'file' || !doc.fileName.endsWith('.lean') ||
            workspace.getWorkspaceFolder(doc.uri) !== folder ||
            (active.document !== doc && active.document !== this.preview)) {
            throw new Error('Return to the original Lean file and run the query again.')
        }
        const saved = active.document === this.preview ? this.saved : undefined
        if (active.document === this.preview && !saved) throw new Error('Run the query again in the proof file.')
        const {version, selection, viewColumn} = saved || {
            version: doc.version, selection: active.selection, viewColumn: active.viewColumn
        }
        const changed = () => doc.isClosed || doc.version !== version
        if (changed() || (requireOriginalVersion && version !== this.queryVersion)) {
            throw new Error('The proof changed. Run the query again.')
        }
        const editor = await window.showTextDocument(doc, {viewColumn, selection, preview: false})
        if (changed() || editor.document !== doc || window.activeTextEditor !== editor ||
            workspace.getWorkspaceFolder(doc.uri) !== folder) {
            throw new Error('Editor changed. Run the query again.')
        }
        this.preview = this.saved = undefined
        return {editor, selection}
    }
}

// Limit the one-click tactic to an empty line or a standalone placeholder.
// In particular, never replace a selection of goal text or an existing tactic.
function tacticRange(document, selection) {
    if (!selection.isSingleLine) return
    const line = document.lineAt(selection.start.line)
    if (!/^(?:sorry|admit)?$/.test(line.text.trim())) return
    const end = line.text.trimEnd().length
    const start = line.firstNonWhitespaceCharacterIndex
    if (start >= line.text.length) return selection.isEmpty ? selection : undefined
    if (selection.start.character < start || selection.end.character > end) return
    return line.range.with(line.range.start.with(undefined, start), line.range.end.with(undefined, end))
}

module.exports = {Target, tacticRange}
