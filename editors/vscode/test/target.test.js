'use strict'

const {test} = require('node:test')
const assert = require('node:assert/strict')
const {Target, tacticRange} = require('../src/target')

function proof() {
    const folder = {}
    const document = {uri: {scheme: 'file'}, fileName: 'Proof.lean', version: 1}
    const editor = {document, viewColumn: 2, selection: {line: 4}}
    const target = new Target(editor)
    const workspace = {getWorkspaceFolder: uri => uri === document.uri ? folder : undefined}
    const window = {
        activeTextEditor: editor,
        async showTextDocument(doc, options) {
            assert.equal(doc, document)
            assert.equal(options.viewColumn, 2)
            this.activeTextEditor = editor
            return editor
        }
    }
    const restore = strict => target.restore(window, workspace, folder, strict)
    return {editor, window, workspace, target, restore}
}

test('restore the last proof selection through same-file and repeated source previews', async () => {
    const {editor, target, window, restore} = proof()
    const selection = editor.selection = {line: 9}
    target.inspect(editor, editor.document)
    editor.selection = {line: 1}
    target.inspect(editor, {})
    window.activeTextEditor = {document: target.preview}
    target.inspect(window.activeTextEditor, {})
    window.activeTextEditor = {document: target.preview}
    assert.deepEqual(await restore(), {editor, selection})
    assert.equal(window.activeTextEditor, editor)
    editor.selection = {line: 12}
    assert.equal((await restore()).selection, editor.selection)
})

test('refuse stale, closed, unrelated and detached insertion targets', async () => {
    for (const invalidate of [
        ({editor}) => { editor.document.version++ },
        ({editor}) => { editor.document.isClosed = true },
        ({window}) => { window.activeTextEditor = {document: {}} },
        ({window}) => { window.activeTextEditor = undefined },
        ({workspace}) => { workspace.getWorkspaceFolder = () => undefined },
        ({window, editor}) => {
            const show = window.showTextDocument.bind(window)
            window.showTextDocument = (...args) => { editor.document.version++; return show(...args) }
        }
    ]) {
        const fixture = proof()
        fixture.target.inspect(fixture.editor, {})
        fixture.window.activeTextEditor = {document: fixture.target.preview}
        invalidate(fixture)
        await assert.rejects(fixture.restore(), /query again/)
    }
})

test('applying a premise requires a fresh goal even before opening a preview', async () => {
    const {editor, restore} = proof()
    editor.document.version++
    await assert.rejects(restore(true), /proof changed/)
    // Raw insertion still supports typing a tactic prefix after querying.
    assert.equal((await restore()).editor, editor)
})

test('apply preserves indentation and only replaces standalone placeholders', () => {
    function range(text, start = 2, end = start, isSingleLine = true) {
        const pos = {with: (_, i) => i}
        const line = {text, firstNonWhitespaceCharacterIndex: text.length - text.trimStart().length,
            range: {start: pos, end: pos, with: (a, b) => [a, b]}}
        return tacticRange({lineAt: () => line}, {start: {character: start}, end: {character: end},
            isEmpty: start === end, isSingleLine})
    }
    assert.deepEqual(range('  sorry  ', 2, 7), [2, 7])
    assert.deepEqual(range('  admit', 5), [2, 7])
    assert.equal(range('  ').isEmpty, true)
    assert.equal(range('  sorry', 0), undefined)
    assert.equal(range('  sorry', 2, 7, false), undefined)
    for (const line of ['  exact h', '  sorry -- todo', '  sorryAx', '  by sorry', '  ⊢ True']) {
        assert.equal(range(line), undefined)
    }
})
