# Leanidx for VS Code

Find Lean 4 declarations by name or notation, or ask which theorems might help with a proof goal. **Standard** combines symbol matching, mathematical structure and proof citations. It runs offline on CPU, with no model download or Python installation.

## First-run setup

The VSIX connects to a **separate Leanidx v0.4 executable**. Download the [Windows x64 or Linux x64 beta kit](https://github.com/toolanzyhhh1234/leanidx-releases/releases) for your workspace host. Each kit includes both files.

1. Extract the kit to a permanent folder outside your project. On Linux, run `chmod +x leanidx` in the extracted folder if needed.
2. In VS Code 1.90 or later, open **Extensions → … → Install from VSIX** and select the `.vsix` file. For WSL or SSH, install the extension and matching executable on the remote host.
3. Open a trusted Lean project folder and a saved `.lean` file. To try a smaller first index, turn off **Leanidx › Include Dependencies** in User Settings before continuing. This limits results to your project.
4. Run **Leanidx: Set Up Leanidx** from the Command Palette. If asked, enter the absolute path to `leanidx.exe` on Windows or `leanidx` on Linux. You can also set **Leanidx › Executable** in User Settings.
5. Choose **Standard → Save and start indexing**. The first build with Mathlib can take several minutes. Subsequent saves update the index automatically.

## Find and use a premise

Try this in a saved file. Put your cursor on `sorry` and run **Leanidx: Find Premises for Goal**.

```lean
theorem exampleSwap (a b : Nat) : a + b = b + a := Nat.add_comm a b

example (x y : Nat) : x + y = y + x := by
  sorry
```

With the [Lean 4 extension](https://marketplace.visualstudio.com/items?itemName=leanprover.lean4) active, Leanidx reads the first goal at the cursor. You can also select a proof state, or type `⊢ x + y = y + x` if prompted. A selection takes priority over the live goal.

Find `exampleSwap` in the Leanidx sidebar. Choose **Apply Premise in Proof** on that result to replace the placeholder with `apply exampleSwap`. Lean checks the result. This action is undoable and only edits a standalone `sorry`, `admit` or blank tactic line.

To look up a declaration directly, run **Leanidx: Search Declarations** and enter `exampleSwap` or `a + b = b + a`. Hover for a preview, press **Enter** to open the source, **Ctrl+C** to copy the name or **Ctrl+Enter** to insert it at your original selection. On macOS use **Cmd**.

## Retrieval modes

Change modes with **Leanidx: Set Up Leanidx**. This affects managed projects on the same host and can trigger reindexing.

| Mode | Use it for | Requirements |
| --- | --- | --- |
| **Basic** | Keywords and proof citations | Leanidx executable |
| **Standard** (default) | Symbolic ranking with mathematical structure and proof citations | Ranker built into the executable |
| **Enhanced** | Additional semantic matching for proof goals | [Enhanced v1 model](https://huggingface.co/toolazyhhh123/leanidx-enhanced) and ONNX Runtime CPU |

For Enhanced, verify the SHA-256 of `leanidx-enhanced-v1.zip` before extracting it outside your project. The v1 digest is `2e388ebf2eef7df8b174bf44b0195c4800e51c8c63641194a91c2a5b8f9044e0`. In setup, select the extracted folder containing `manifest.json` and the absolute path to your trusted ONNX Runtime shared library (`.dll`, `.so` or `.dylib`). The extension checks both encoders before saving. The advanced **Sparse token overlap** setting requires a separate compatible ranker.

## Indexing and privacy

- The extension starts the local CLI only in a trusted workspace when requested. Queries go to the CLI over standard input. Managed indexes use VS Code workspace storage and can contain source text.
- With **Include Dependencies** enabled, Leanidx reads installed Lake dependencies. For core declarations such as `Nat.add_comm`, set **Toolchain Directory** to the matching Lean toolchain’s `src/lean` directory containing `Init.lean`.
- No prebuilt Mathlib pack is required. If you have a trusted matching pack, run **Leanidx: Install Mathlib Pack**. Downloads require an explicitly configured source and your selection. Leanidx checks the archive digest and verifies source compatibility before reuse.
- Add rules to `.leanidxignore` in the project root to skip files, for example `/Scratch/` or `**/*.tmp.lean`. Ignoring imported modules can remove useful premises.
- A lock marks a private declaration. You can inspect it, but Lean cannot directly use an imported private helper by its source name. Enable **Exclude Private** to filter these suggestions.

## Troubleshooting

- **Missing or outdated results** — Save your changes and run **Refresh Results**. Goal visibility is approximate. Check any suggested proof in Lean.
- **Executable not found** — Check **Leanidx › Executable** on the workspace host. In WSL, use a Linux executable and preferably keep the project and cache under your Linux home directory.
- **Slow first build** — Check **Leanidx: Show Output** for progress. **Cancel and Stop Project** stops the watcher and reader. Your next query restarts them.
- **Prebuilt index** — In a single-folder window, **Index Directory** opens a read-only index. Run a matching CLI watcher separately or clear this setting to resume managed indexing.

Leanidx for VS Code is licensed under Apache-2.0.
