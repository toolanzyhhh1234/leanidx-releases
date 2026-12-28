# Leanidx for VS Code

Find Lean 4 declarations by name or notation, or ask which theorems might help with a proof goal. **Standard** combines symbol matching, mathematical structure and proof citations. It runs offline on CPU, with no model download or Python installation.

## First-run setup

The platform packages include the native engine for **Windows x64**, **Linux x64** (glibc 2.28+ with the GCC runtime, including WSL2) and **Apple Silicon** (macOS 14+). Basic and Standard work offline immediately. Enhanced is optional.

1. Install **Leanidx** (`leanidx.leanidx`) in VS Code 1.90 or later. For WSL or SSH, install it on the remote workspace host. For manual installation, select the matching platform VSIX using **Extensions → … → Install from VSIX**.
2. If you used the original GitHub beta, uninstall the old `toolanzyhhh1234.leanidx` extension to avoid duplicate commands. Clear **Leanidx › Executable** in User Settings to switch from an explicit CLI path to the included engine.
3. Open a trusted Lean project folder and a saved `.lean` file. For a smaller first index, turn off **Leanidx › Include Dependencies** in User Settings.
4. Run **Leanidx: Set Up Leanidx** from the Command Palette and choose **Standard → Save and start indexing**. The first build with Mathlib can take several minutes. Subsequent saves update the index automatically.

For source builds or a universal VSIX without a bundled engine, install a [standalone Leanidx v0.4 CLI](https://github.com/toolanzyhhh1234/leanidx-releases/releases) on the workspace host and add it to PATH or set **Leanidx › Executable** to its absolute path.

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

### Enable Enhanced

Run **Leanidx: Set Up Leanidx → Enhanced → Download and enable Enhanced**. The bundled engine downloads the model from Hugging Face and Microsoft's CPU runtime from PyPI. No Python, account or GPU is needed. Allow about 350 MiB of free space during installation, plus room for your project index.

| Workspace host | One-time download |
| --- | ---: |
| Windows x64 | 132 MiB |
| Linux x64 or WSL2 | 142 MiB |
| macOS on Apple Silicon | 137 MiB |

Leanidx verifies the archives by SHA-256 and tests both encoders locally with fixed inputs. Choose **Save and start indexing** to switch modes. Until you save, your current settings stay in effect. A large dependency such as Mathlib can take much longer to index in Enhanced. To try a project on its own first, turn off **Include Dependencies**.

Projects on the same host share the installation. Use **Use installed Enhanced** to switch back offline. On an offline host, **Install from a local folder** accepts the original model ZIP and runtime wheel named in the prompt. Leave both archives intact. **Use custom paths** accepts an extracted model and a trusted ONNX Runtime library. Saving a managed installation clears those custom path settings. Older external executables may only offer manual setup. Clear **Leanidx › Executable** to use the bundled installer.

The advanced **Sparse token overlap** setting requires a separate compatible ranker.

## Indexing and privacy

- The extension starts the local CLI only in a trusted workspace when requested. Queries go to the CLI over standard input. Managed indexes use VS Code workspace storage and can contain source text.
- With **Include Dependencies** enabled, Leanidx reads installed Lake dependencies. For core declarations such as `Nat.add_comm`, set **Toolchain Directory** to the matching Lean toolchain’s `src/lean` directory containing `Init.lean`.
- No prebuilt Mathlib pack is required. If you have a trusted matching pack, run **Leanidx: Install Mathlib Pack**. Downloads require an explicitly configured source and your selection. Leanidx checks the archive digest and verifies source compatibility before reuse.
- Add rules to `.leanidxignore` in the project root to skip files, for example `/Scratch/` or `**/*.tmp.lean`. Ignoring imported modules can remove useful premises.
- A lock marks a private declaration. You can inspect it, but Lean cannot directly use an imported private helper by its source name. Enable **Exclude Private** to filter these suggestions.

## Troubleshooting

- **Missing or outdated results** — Save your changes and run **Refresh Results**. Goal visibility is approximate. Check any suggested proof in Lean.
- **Enhanced runtime failed to load** — On Windows, check the [Microsoft Visual C++ x64 Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist). Linux needs the system C++ runtime. Standard works without the Enhanced runtime.
- **Executable not found** — Check **Leanidx › Executable** on the workspace host. In WSL, use a Linux executable and preferably keep the project and cache under your Linux home directory.
- **Slow first build** — Check **Leanidx: Show Output** for progress. **Cancel and Stop Project** stops the watcher and reader. Your next query restarts them.
- **Prebuilt index** — In a single-folder window, **Index Directory** opens a read-only index. Run a matching CLI watcher separately or clear this setting to resume managed indexing.

Leanidx for VS Code is licensed under Apache-2.0.
