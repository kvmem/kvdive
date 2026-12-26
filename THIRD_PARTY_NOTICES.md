# Third-Party Notices

KV-Dive is licensed under the [MIT License](LICENSE). Third-party components retain their respective licenses.

## Runtime Assets (Not Bundled in Git)

KV-Dive expects external local voice and LLM assets to be installed separately on the user's machine. Each third-party project is governed by its own license:

| Component | Role | License | Project |
|---|---|---|---|
| **KVMem** | Local OpenAI-compatible multimodal LLM server with multi-slot KV cache retention | Apache-2.0 | <https://github.com/kvmem/kvmem> |
| **llama.cpp (`llama-server`)** | Local inference server used for `Qwen3-ASR` | MIT | <https://github.com/ggml-org/llama.cpp> |
| **Qwen3-ASR** | Local speech-to-text GGUF weights + multimodal projector | Apache-2.0 | <https://huggingface.co/Qwen> |
| **sherpa-onnx** | Native C-API runtime for local voice activity detection | Apache-2.0 | <https://github.com/k2-fsa/sherpa-onnx> |
| **ONNX Runtime** | Inference backend loaded alongside `sherpa-onnx` | MIT | <https://github.com/microsoft/onnxruntime> |
| **Silero VAD** | Voice activity detection ONNX model (`silero_vad.onnx`) | MIT | <https://github.com/snakers4/silero-vad> |

## Rust Crates

All Rust crate dependencies are declared in `Cargo.toml` and pinned in `Cargo.lock` (all permissive MIT / Apache-2.0 / BSD / ISC / Unicode-3.0 licenses).
