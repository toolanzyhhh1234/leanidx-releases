'use strict'

const {test} = require('node:test')
const assert = require('node:assert/strict')
const {premiseEditor} = require('../src/context')

function fixture() {
    const document = {fileName: 'Main.lean', uri: {scheme: 'file'}, version: 1}
    const make = viewColumn => ({document, viewColumn, selection: {isEqual(other) { return other === this }}})
    const left = make(1), right = make(2)
    const workspace = {getWorkspaceFolder: () => ({}), asRelativePath: () => 'Main.lean'}
    const window = {
        visibleTextEditors: [left, right],
        onDidChangeActiveTextEditor(fn) { this.changed = fn },
        focus(editor) { this.activeTextEditor = editor; this.changed(editor) },
        async showTextDocument(doc, {viewColumn}) {
            const editor = this.visibleTextEditors.find(e => e.document === doc && e.viewColumn === viewColumn)
            this.focus(editor)
            return editor
        }
    }
    return {left, right, window, workspace, get: premiseEditor({window, workspace}, [])}
}

test('InfoView restores the most recent visible proof split and its selection', async () => {
    const {left, right, window, get} = fixture()
    window.focus(left)
    window.focus(right)
    const before = right.selection
    window.focus(undefined)
    assert.equal(await get(), right)
    assert.equal(window.activeTextEditor, right)
    assert.equal(right.selection, before)
    window.focus(left)
    assert.equal(await get(), left)
})

test('first use from InfoView resolves one visible file or asks before choosing a split', async () => {
    const {left, right, window, get} = fixture()
    window.showQuickPick = async () => undefined
    assert.equal(await get(), undefined)
    assert.equal(window.activeTextEditor, undefined)
    window.showQuickPick = async items => items[1]
    assert.equal(await get(), right)
    window.focus(undefined)
    window.visibleTextEditors = [left]
    assert.equal(await get(), left)
})

test('never take over an unrelated editor or restore a closed or detached proof', async () => {
    const {left, window, workspace, get} = fixture()
    window.focus(left)
    window.focus({document: {...left.document, fileName: 'notes.md'}})
    await assert.rejects(get(), /Open a .lean/)
    window.focus(undefined)
    left.document.isClosed = true
    await assert.rejects(get(), /Open a .lean/)
    left.document.isClosed = false
    workspace.getWorkspaceFolder = () => undefined
    await assert.rejects(get(), /Open a .lean/)
})

test('reject selection or document changes while returning from InfoView', async () => {
    for (const change of [e => { e.selection = {} }, e => { e.document.version++ }]) {
        const {left, window, get} = fixture()
        window.visibleTextEditors = [left]
        const show = window.showTextDocument.bind(window)
        window.showTextDocument = async (...args) => {
            const editor = await show(...args)
            change(editor)
            return editor
        }
        await assert.rejects(get(), /Editor changed/)
    }
})
