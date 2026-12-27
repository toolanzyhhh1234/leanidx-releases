'use strict'

const fs = require('node:fs/promises')
const path = require('node:path')

// Each checksum is pinned to a Mathlib revision. A workspace or mirror
// cannot override a pin or add entries.
const revision = '58f6e1abecd1dd1ec62c854c5c1d0aa266502bcf'
const catalog = [
    {revision: '0e16bffea0a1b2664111fb1cfeb46c94e4a92604', label: 'Sparse (Mathlib only)',
        file: 'leanidx-mathlib-0e16bffe-v1.zip', bytes: 111468477,
        sha: '9ee4e852451a6d5ad49068801e414a85f4b24dd55a2378bf776ef9a3b724baec'},
    {revision, label: 'Sparse (Mathlib only)',
        file: 'leanidx-mathlib-58f6e1ab-v1.zip', bytes: 131385121,
        sha: '5bdb34d7c64bd4d1d6dda744730b0931bf3d8cbbee9715fbd479e6c23add9cf6'},
    {revision, label: 'Sparse + Lake dependencies',
        file: 'leanidx-mathlib-58f6e1ab-lake-v1.zip', bytes: 135037164,
        sha: '730181db2400652a2e87adcd37547f919c32000a06750f2fcdcdae991d0979fc'},
    {revision, label: 'Enhanced + Lake dependencies', dense: true,
        file: 'leanidx-mathlib-58f6e1ab-lake-cite-v1.zip', bytes: 283379063,
        sha: '0d6e31fae64921ffe051bf234f66ee965c10744a954bffc069481cc47b6a42ee'}
]

async function projectRevision(root) {
    if (!root) return
    const file = path.join(root, 'lake-manifest.json')
    try {
        const stat = await fs.lstat(file)
        if (!stat.isFile() || stat.size > 1024 * 1024) return
        const {packages} = JSON.parse(await fs.readFile(file, 'utf8'))
        if (!Array.isArray(packages)) return
        const entries = packages.filter(p => p?.name === 'mathlib')
        const [entry] = entries
        if (entries.length === 1 && entry.type === 'git' && typeof entry.rev === 'string' &&
            /^[0-9a-f]{40}$/i.test(entry.rev)) return entry.rev.toLowerCase()
    } catch { /* Discovery is optional. Manual ZIP installation remains available. */ }
}

function packSource(value) {
    if (!value) return
    if (typeof value === 'string' && !/[\x00-\x1f\u202a-\u202e\u2066-\u2069]/.test(value)) {
        if (path.isAbsolute(value)) return {directory: value}
        if (/^https:\/\/[^/]/i.test(value) && !/[?#\\]/.test(value)) {
            const base = new URL(value)
            if (!base.username && !base.password) {
                if (!base.pathname.endsWith('/')) base.pathname += '/'
                return {base}
            }
        }
    }
    throw new Error('Expected a local folder or HTTPS mirror.')
}

async function discover(root, settings) {
    const rev = await projectRevision(root)
    const packs = catalog.filter(p => p.revision === rev)
    if (!packs.length) return {hint: rev ? 'No catalog match for ' + rev.slice(0, 8) : 'Verify a local ZIP'}
    const prefix = 'Mathlib ' + rev.slice(0, 8) + ' · '
    // Machine scope plus globalValue prevents a workspace from choosing a server.
    let source
    try { source = packSource(settings.inspect('mathlibPackSource')?.globalValue) } catch {
        return {hint: prefix + 'Check Mathlib Pack Source', choices: []}
    }
    if (!source) return {hint: prefix + packs.length + ' in catalog · Choose a source', choices: []}
    const choices = []
    for (const pack of packs) {
        const size = Math.ceil(pack.bytes / 1048576) + ' MiB'
        const description = size + (pack.dense ? ' · Needs model + ONNX' : '')
        if (source.directory) {
            const file = path.join(source.directory, pack.file)
            const stat = await fs.lstat(file).catch(() => undefined)
            if (stat?.isFile() && stat.size === pack.bytes) {
                choices.push({label: 'Install · ' + pack.label, description, detail: file, file, pack})
            }
        } else {
            const url = new URL(pack.file, source.base)
            choices.push({label: 'Download and install · ' + pack.label, description, detail: url.href, url, pack})
        }
    }
    const hint = source.base ? 'HTTPS mirror · ' + source.base.host :
        choices.length ? choices.length + ' in local folder' : 'No matching ZIP in folder'
    return {choices, hint: prefix + hint}
}

module.exports = {catalog, discover, packSource, projectRevision}
