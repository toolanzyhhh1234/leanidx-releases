# Leanidx for Lean 4

Find a declaration by name or notation, or ask which theorems might help prove the goal at your cursor. Leanidx indexes Lean source files locally. One Rust engine powers the command line, VS Code and the Model Context Protocol (MCP) server.

**[Install in VS Code](https://marketplace.visualstudio.com/items?itemName=leanidx.leanidx)** · [Download beta 2](https://github.com/toolanzyhhh1234/leanidx-releases/releases/tag/v0.4.0-beta.2) · [Editor guide](editors/vscode/README.md) · [Report an issue](https://github.com/toolanzyhhh1234/leanidx-releases/issues)

The technical report and paper are coming soon.

## Start in VS Code

1. Install **Leanidx** (`leanidx.leanidx`) in VS Code 1.90 or later. Choose the pre-release version. For WSL or SSH, install it on the workspace host. Alternatively, run `code --install-extension leanidx.leanidx --pre-release`.
2. Open the [Demo](Demo) folder from this repository or your own trusted Lean project. Open a saved `.lean` file and run **Leanidx: Set Up Leanidx → Standard → Save and start indexing**.
3. In the demo, run **Leanidx: Search Declarations** and look up `Sum.commute`. Try **Leanidx: Find Premises for Goal** at the `sorry` in `Main.lean`. Select or enter `x + y = y + x` if no live goal is available.

The [Lean 4 extension](https://marketplace.visualstudio.com/items?itemName=leanprover.lean4) provides live goals. The editor includes the native executable. Standard works offline without Python, a GPU or a running Lean environment.

**Upgrading from beta 1?** Remove the old `toolanzyhhh1234.leanidx` extension if installed. Clear **Leanidx › Executable** to use the included engine. A standalone CLI installation is optional.

## Manual downloads

Choose the platform where your files live. Use the VSIX for **Extensions → … → Install from VSIX** or extract a ZIP for terminal and agent use. Each CLI kit includes the same native engine as its VSIX, the demo and license notices.

| Workspace host | VS Code 0.4.14 | CLI and MCP 0.4.0-dev.33 |
| --- | --- | --- |
| Windows x64 | [VSIX](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.2/leanidx-win32-x64-0.4.14.vsix) | [ZIP](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.2/leanidx-win32-x64-dev33.zip) |
| Linux x64 or WSL2, glibc 2.28+ | [VSIX](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.2/leanidx-linux-x64-0.4.14.vsix) | [ZIP](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.2/leanidx-linux-x64-dev33.zip) |
| Apple Silicon, macOS 14+ | [VSIX](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.2/leanidx-darwin-arm64-0.4.14.vsix) | [ZIP](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.2/leanidx-darwin-arm64-dev33.zip) |

Verify the download against [SHA256SUMS](https://github.com/toolanzyhhh1234/leanidx-releases/releases/download/v0.4.0-beta.2/SHA256SUMS) with `Get-FileHash` in PowerShell, `sha256sum` on Linux or `shasum -a 256` on macOS. The standalone Windows executable is unsigned. The Mac executable is ad hoc signed without Apple notarization. Local security settings may restrict first launch. If a download is blocked, you can build from source below. In WSL2 use the Linux build and keep your repository and cache under your Linux home directory.

## Try the CLI

Run these commands from the extracted kit. In Windows PowerShell use `.\leanidx.exe` in place of `./leanidx`. On Linux or macOS, run `chmod +x leanidx` if needed.

```sh
./leanidx index Demo --out demo-index --toolchain none --offline
./leanidx lookup Sum.commute --index demo-index --offline
./leanidx premises --index demo-index --file Main.lean --line 5 --state 'x + y = y + x' --exclude-private --offline
```

For your own project, replace `Demo` and choose a dedicated index directory outside the source tree. Add `--include-deps` to read installed Lake dependencies. The first Mathlib build can take several minutes. Add `--watch` to run the native Rust watcher and update the index on saves, or repeat the original command after editing. VS Code manages its own index by default.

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
- **Enhanced** adds semantic matching for premises. In VS Code select **Set Up Leanidx → Enhanced → Download and enable Enhanced**, then **Save and start indexing**. From the terminal, use the commands below.

```sh
./leanidx install enhanced
./leanidx models verify --offline
./leanidx index Demo --out enhanced-index --toolchain none --premise-profile enhanced --offline
./leanidx premises --index enhanced-index --file Main.lean --line 5 --state 'x + y = y + x' --offline
```

The installer verifies the [Enhanced v1 model](https://huggingface.co/toolazyhhh123/leanidx-enhanced) and the [platform-specific ONNX Runtime CPU archive](rust/runtimes.json) before testing both encoders. Allow 132–142 MiB for the download. The editor and CLI share one installation per user and host with the same cache settings. No account or Python installation is required. Windows Enhanced needs the [Microsoft Visual C++ x64 Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist). Linux Enhanced needs the system C++ runtime.

For offline installation, run `./leanidx models list --json` on the target host. Transfer the [original model ZIP](https://huggingface.co/toolazyhhh123/leanidx-enhanced/resolve/afa94cb215400f59e878615f31c704156f17b0e4/leanidx-enhanced-v1.zip) and the named runtime wheel together. Run `./leanidx install enhanced --from /path/to/folder --offline`. Before removing Enhanced, switch to Standard and stop active watchers and MCP sessions. Run `./leanidx uninstall enhanced` to remove the managed installation while keeping your indexes.

## Beta limitations

Leanidx approximates visibility from source. Verify suggestions in Lean. Indexes may contain project text. Keep them local and only share results with trusted clients. If you force-stop an indexer, it can leave a temporary file. Restart the same indexing command to recover.

## Build from source

The [source repository](https://github.com/toolanzyhhh1234/leanidx-releases) contains the native engine, Standard ranker and extension. Use Rust 1.91.1 or a compatible newer stable toolchain. From its root, run `cargo build --release --locked --bin leanidx` and `cargo test --release --locked`. For VS Code, run `npm test` from `editors/vscode` with Node.js 22 or newer. To create a development VSIX that uses an external CLI, run `npx --yes --package @vscode/vsce@4.1.1 vsce package --no-dependencies --pre-release` there.

Leanidx is licensed under [Apache-2.0](LICENSE). See [NOTICE](NOTICE) for model credits. The binary kits contain third-party notices.
