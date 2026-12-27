# Leanidx for Lean 4

Find a declaration by name or notation, or ask which theorems might help prove the goal at your cursor. Leanidx indexes Lean source files locally. One Rust engine powers the command line, VS Code and the Model Context Protocol (MCP) server.

**[Download v0.4 beta 1](https://github.com/toolanzyhhh1234/leanidx-releases/releases/tag/v0.4.0-beta.1)** · [VS Code guide](https://github.com/toolanzyhhh1234/leanidx-releases/blob/v0.4.0-beta.1/editors/vscode/README.md) · [Report an issue](https://github.com/toolanzyhhh1234/leanidx-releases/issues)

The technical report and paper are coming soon.

## Choose a download

| Workspace host | Kit |
| --- | --- |
| Windows x64 | [Windows ZIP](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.1/leanidx-windows-x64.zip) |
| Linux x64 or WSL2 with glibc 2.28+ and the GCC runtime | [Linux ZIP](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.1/leanidx-linux-x64.zip) |

Each ZIP includes the standalone CLI and MCP executable, the VS Code extension, a tiny Lean project and licenses. The unsigned executable reports `0.4.0-dev.31`. The VSIX version is `0.4.10`. Verify the ZIP with `Get-FileHash` in PowerShell or `sha256sum` on Linux against [SHA256SUMS](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.1/SHA256SUMS). Extract it outside your project.

## Use VS Code

1. In VS Code 1.90 or later, choose **Extensions → … → Install from VSIX** and select `leanidx-0.4.10.vsix` from the kit.
2. Open the included **Demo** folder or your own trusted project. Open a saved `.lean` file and run **Leanidx: Set Up Leanidx**. Give it the absolute path of the extracted `leanidx.exe` or `leanidx`. In WSL, use the Linux kit on the WSL host. Keep projects and indexes in the Linux home directory.
3. Choose **Standard → Save and start indexing**. Run **Leanidx: Search Declarations** and look up `Sum.commute` in the demo. Try **Leanidx: Find Premises for Goal** at the `sorry` in `Main.lean`. Select or enter `x + y = y + x` if no live goal is available.

The [Lean 4 extension](https://marketplace.visualstudio.com/items?itemName=leanprover.lean4) provides live goals. Standalone retrieval works offline without a running Lean environment, Python or a GPU.

## Try the CLI

Run these commands from the extracted kit. In Windows PowerShell use `.\leanidx.exe` in place of `./leanidx`. On Linux, run `chmod +x leanidx` if needed.

```sh
./leanidx index Demo --out demo-index --toolchain none --offline
./leanidx lookup Sum.commute --index demo-index --offline
./leanidx premises --index demo-index --file Main.lean --line 5 --state 'x + y = y + x' --exclude-private --offline
```

For your own project, replace `Demo` and choose a dedicated index directory outside the source tree. Add `--include-deps` to read installed Lake dependencies. The first Mathlib build can take several minutes. Add `--watch` to update the index on saves, or repeat the original command after editing. VS Code manages its own index by default.

## Connect an MCP client

Index the project first. Replace both paths below with absolute paths on your host. For Windows use the path to `leanidx.exe` and escape backslashes in JSON.

```json
{
  "mcpServers": {
    "leanidx": {
      "command": "/opt/leanidx/leanidx",
      "args": ["mcp", "--index", "/path/to/demo-index", "--offline"]
    }
  }
}
```

Try `leanidx_lookup` with `{"name":"Sum.commute"}`. The read-only server also provides `leanidx_health`, `leanidx_search`, `leanidx_premises` and `leanidx_more`. It follows completed index updates while a separate watcher runs.

## Choose a retrieval mode

- **Standard** is the default. It combines symbols, expression structure and proof citations using an embedded ranking model. No model download is needed.
- **Basic** uses no learned scoring. Select it with `--premise-profile baseline` when indexing.
- **Enhanced** adds semantic matching for premises. Download [Enhanced v1](https://huggingface.co/toolazyhhh123/leanidx-enhanced) separately and install ONNX Runtime CPU. Set `LEANIDX_ORT_LIB` to the full library path. Use `--premise-profile hpsearch --premise-bundle /absolute/model/folder` when indexing and supply the same bundle when querying.

## Beta limitations

Leanidx approximates visibility from source. Verify suggestions in Lean. Indexes may contain project text. Keep them local and only share results with trusted clients. If you force-stop an indexer, it can leave a temporary file. Restart the same indexing command to recover.

## Build from source

The [source repository](https://github.com/toolanzyhhh1234/leanidx-releases) contains the native engine, Standard ranker and extension. Use Rust 1.91.1 or a compatible newer stable toolchain. From its root, run `cargo build --release --locked --bin leanidx` and `cargo test --release --locked`. For VS Code, run `npm test` from `editors/vscode` with Node.js 22 or newer. To create a VSIX, run `npx --yes --package @vscode/vsce@4.1.1 vsce package --no-dependencies --pre-release` there.

Leanidx is licensed under [Apache-2.0](LICENSE). See [NOTICE](NOTICE) for model credits. The binary kits contain third-party notices.
