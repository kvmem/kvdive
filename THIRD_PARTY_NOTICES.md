# Third-Party Notices

KV-Dive is licensed under the [MIT License](LICENSE). Third-party components retain their respective licenses.

## Runtime Assets (Not Bundled in Git)

KV-Dive expects external local voice and LLM assets to be installed separately on the user's machine. Each third-party project is governed by its own license:

| Component | Role | License | Project |
|---|---|---|---|
| **KVMem** | Local OpenAI-compatible multimodal LLM server with multi-slot KV cache retention | Apache-2.0 | <https://github.com/kvmem/kvmem> |
| **SenseVoice-Small (INT8 ONNX)** | Recommended in-process local CPU speech-to-text model loaded via `sherpa-onnx` | Apache-2.0 | <https://github.com/FunAudioLLM/SenseVoice> |
| **llama.cpp (`llama-server`)** | Optional local inference server used for `Qwen3-ASR` | MIT | <https://github.com/ggml-org/llama.cpp> |
| **Qwen3-ASR** | Optional local speech-to-text GGUF weights + multimodal projector | Apache-2.0 | <https://huggingface.co/Qwen> |
| **sherpa-onnx** | Native C-API runtime for local Silero VAD and in-process SenseVoice ASR | Apache-2.0 | <https://github.com/k2-fsa/sherpa-onnx> |
| **ONNX Runtime** | Inference backend loaded alongside `sherpa-onnx` | MIT | <https://github.com/microsoft/onnxruntime> |
| **Silero VAD** | Voice activity detection ONNX model (`silero_vad.onnx`) | MIT | <https://github.com/snakers4/silero-vad> |

## Optional OS GUI Runtimes (System-Provided, Not Bundled)

When the frosted-glass HTML HUD is enabled (default), KV-Dive hosts it inside the operating system's native webview runtime and falls back automatically to pure-native GDI (Windows) or X11 (Linux) rendering if unavailable or when `DIVE_HUD_NATIVE=1`:

| Component | Platform | License | Notes |
|---|---|---|---|
| **Microsoft Edge WebView2 Runtime** | Windows | Microsoft Software License Terms | Preinstalled on Windows 11; dynamically discovered at runtime via `webview2-com` |
| **GTK 3 & WebKit2GTK (PyGObject)** | Linux | LGPL-2.1 / BSD-2-Clause | Dynamically invoked via system `python3-gi` + `gir1.2-webkit2-4.1` (or `4.0`) when present |

## Rust Crates

All Rust crate dependencies are declared in `Cargo.toml` and pinned in `Cargo.lock`. Every workspace dependency uses a permissive license (MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0, or CDLA-Permissive-2.0).
