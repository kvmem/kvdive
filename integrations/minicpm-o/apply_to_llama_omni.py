#!/usr/bin/env python3
"""Optionally apply or revert single-model shared-weight `/v1/chat/completions`
with Longest-Common-Prefix (LCP) KV-cache reuse on an `OpenBMB/llama.cpp-omni` tree.

Note: `integrations/minicpm-o/bridge.py` works out of the box against an
unmodified stock `llama-omni-server` via `turn_based` WebSocket `/backend`.
Applying this optional C++ hook unlocks sub-second LCP KV prefix reuse across
KV-Dive's ~4,000-token agent/router prompts while sharing the exact same loaded
`llama_model` weights in VRAM (zero duplicate model loading).

Usage:
    python3 integrations/minicpm-o/apply_to_llama_omni.py /path/to/llama.cpp-omni
    python3 integrations/minicpm-o/apply_to_llama_omni.py --check /path/to/llama.cpp-omni
    python3 integrations/minicpm-o/apply_to_llama_omni.py --revert /path/to/llama.cpp-omni
"""
from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys


MARKER_BEGIN = "// BEGIN KVDIVE_MINICPM_SHARED_CHAT"
MARKER_END = "// END KVDIVE_MINICPM_SHARED_CHAT"
ANCHOR = '    svr.WebSocket("/backend", [&](const httplib::Request &, httplib::ws::WebSocket & ws) {'

SHARED_CHAT_BLOCK = """    // BEGIN KVDIVE_MINICPM_SHARED_CHAT
    auto chat_mutex = std::make_shared<std::mutex>();
    auto chat_ctx_holder = std::make_shared<llama_context *>(nullptr);
    auto chat_model_holder = std::make_shared<llama_model *>(nullptr);
    auto chat_prev_tokens = std::make_shared<std::vector<llama_token>>();

    svr.Post("/v1/chat/completions", [&, chat_mutex, chat_ctx_holder, chat_model_holder, chat_prev_tokens](const httplib::Request & req, httplib::Response & res) {
        std::lock_guard<std::mutex> lock(*chat_mutex);
        json body;
        try {
            body = json::parse(req.body);
        } catch (const std::exception & e) {
            res_error(res, format_error_response(std::string("Invalid JSON: ") + e.what()));
            return;
        }

        llama_model * model = nullptr;
        {
            std::lock_guard<std::mutex> olock(state.octx_mutex);
            if (state.octx) {
                if (state.octx->shared_models && state.octx->shared_models->llm) {
                    model = state.octx->shared_models->llm.get();
                } else if (state.octx->model) {
                    model = state.octx->model;
                }
            }
        }
        if (!model) {
            res_error(res, format_error_response("Shared MiniCPM-o model not initialized yet; open /backend session first", "service_unavailable"));
            res.status = 503;
            return;
        }

        int active_n_ctx = 8192;
        if (*chat_model_holder != model) {
            if (*chat_ctx_holder) {
                llama_free(*chat_ctx_holder);
                *chat_ctx_holder = nullptr;
            }
            for (int try_ctx : {8192, 4096, 2048}) {
                llama_context_params cparams = llama_context_default_params();
                cparams.n_ctx = try_ctx;
                cparams.n_batch = std::min(1024, try_ctx);
                cparams.n_ubatch = std::min(512, try_ctx);
                cparams.n_threads = 8;
                cparams.n_threads_batch = 8;
                cparams.flash_attn_type = LLAMA_FLASH_ATTN_TYPE_ENABLED;
                *chat_ctx_holder = llama_init_from_model(model, cparams);
                if (*chat_ctx_holder) {
                    active_n_ctx = try_ctx;
                    break;
                }
            }
            if (!*chat_ctx_holder) {
                res_error(res, format_error_response("Failed to create shared llama_context", "internal_error"));
                res.status = 500;
                return;
            }
            *chat_model_holder = model;
            chat_prev_tokens->clear();
        } else if (*chat_ctx_holder) {
            active_n_ctx = (int)llama_n_ctx(*chat_ctx_holder);
        }

        llama_context * ctx = *chat_ctx_holder;
        const llama_vocab * vocab = llama_model_get_vocab(model);

        std::string prompt;
        if (body.contains("messages") && body["messages"].is_array()) {
            for (const auto & m : body["messages"]) {
                std::string role = m.value("role", "user");
                std::string content = m.value("content", "");
                prompt += "<|im_start|>" + role + "\\n" + content + "<|im_end|>\\n";
            }
        }
        prompt += "<|im_start|>assistant\\n<think>\\n\\n</think>\\n\\n";

        int max_tokens = body.value("max_tokens", 128);
        if (max_tokens < 1) max_tokens = 1;
        if (max_tokens > 1536) max_tokens = 1536;

        std::vector<llama_token> tokens(prompt.size() + 32);
        int n_tok = llama_tokenize(vocab, prompt.c_str(), (int)prompt.size(), tokens.data(), (int)tokens.size(), true, true);
        if (n_tok < 0) {
            tokens.resize(-n_tok);
            n_tok = llama_tokenize(vocab, prompt.c_str(), (int)prompt.size(), tokens.data(), (int)tokens.size(), true, true);
        }
        tokens.resize(n_tok);

        const int max_prompt = std::max(256, active_n_ctx - max_tokens - 32);
        if (n_tok > max_prompt) {
            tokens.erase(tokens.begin(), tokens.begin() + (n_tok - max_prompt));
            n_tok = (int)tokens.size();
        }

        int lcp = 0;
        const int prev_n = (int)chat_prev_tokens->size();
        while (lcp < prev_n && lcp < n_tok - 1 && (*chat_prev_tokens)[lcp] == tokens[lcp]) {
            ++lcp;
        }
        auto * mem = llama_get_memory(ctx);
        if (lcp == 0 || !llama_memory_seq_rm(mem, 0, lcp, -1)) {
            llama_memory_clear(mem, true);
            lcp = 0;
        }

        const int chunk_sz = 1024;
        llama_batch batch = llama_batch_init(chunk_sz, 0, 1);
        for (int offset = lcp; offset < n_tok; offset += chunk_sz) {
            int cur = std::min(chunk_sz, n_tok - offset);
            for (int i = 0; i < cur; ++i) {
                batch.token[i] = tokens[offset + i];
                batch.pos[i] = offset + i;
                batch.n_seq_id[i] = 1;
                batch.seq_id[i][0] = 0;
                batch.logits[i] = (offset + i == n_tok - 1) ? 1 : 0;
            }
            batch.n_tokens = cur;
            if (llama_decode(ctx, batch) != 0) {
                llama_batch_free(batch);
                chat_prev_tokens->clear();
                res_error(res, format_error_response("llama_decode prefill failed", "internal_error"));
                res.status = 500;
                return;
            }
        }

        *chat_prev_tokens = tokens;
        std::string out_text;
        int n_gen = 0;
        int n_vocab = llama_vocab_n_tokens(vocab);
        int cur_pos = n_tok;
        for (int step = 0; step < max_tokens; ++step) {
            const float * logits = llama_get_logits_ith(ctx, -1);
            llama_token best = 0;
            float best_val = logits[0];
            for (int v = 1; v < n_vocab; ++v) {
                if (logits[v] > best_val) { best_val = logits[v]; best = v; }
            }
            if (llama_vocab_is_eog(vocab, best)) break;
            char piece[256];
            int plen = llama_token_to_piece(vocab, best, piece, sizeof(piece), 0, true);
            if (plen > 0) {
                std::string s(piece, plen);
                if (s == "<|im_end|>") break;
                out_text += s;
            }
            n_gen++;
            batch.n_tokens = 1;
            batch.token[0] = best;
            batch.pos[0] = cur_pos++;
            batch.n_seq_id[0] = 1;
            batch.seq_id[0][0] = 0;
            batch.logits[0] = 1;
            if (llama_decode(ctx, batch) != 0) break;
        }
        llama_batch_free(batch);

        res_ok(res, {
            {"id", "omni-shared-chat"},
            {"object", "chat.completion"},
            {"model", body.value("model", "minicpm-o-5.5")},
            {"choices", json::array({
                {{"index", 0}, {"message", {{"role", "assistant"}, {"content", out_text}}}, {"finish_reason", "stop"}}
            })},
            {"usage", {{"prompt_tokens", n_tok}, {"completion_tokens", n_gen}, {"total_tokens", n_tok + n_gen}, {"prompt_tokens_details", {{"cached_tokens", lcp}}}}}
        });
    });
    // END KVDIVE_MINICPM_SHARED_CHAT

"""


def resolve_server_omni_cpp(root: Path) -> Path:
    if root.is_file() and root.name == "server-omni.cpp":
        return root
    candidate = root / "tools" / "server" / "server-omni.cpp"
    if candidate.is_file():
        return candidate
    raise FileNotFoundError(f"Could not find tools/server/server-omni.cpp under {root}")


def apply_patch(target: Path) -> bool:
    src = target.read_text(encoding="utf-8")
    if MARKER_BEGIN in src:
        return False
    if ANCHOR not in src:
        raise RuntimeError(f"Anchor not found in {target}: {ANCHOR}")
    patched = src.replace(ANCHOR, SHARED_CHAT_BLOCK + ANCHOR, 1)
    target.write_text(patched, encoding="utf-8")
    return True


def revert_patch(target: Path) -> bool:
    src = target.read_text(encoding="utf-8")
    if MARKER_BEGIN not in src:
        return False
    pattern = re.compile(
        r"^[ \t]*// BEGIN KVDIVE_MINICPM_SHARED_CHAT[\s\S]*?// END KVDIVE_MINICPM_SHARED_CHAT\n\n?",
        re.MULTILINE,
    )
    reverted, count = pattern.subn("", src)
    if count == 0:
        raise RuntimeError(f"Malformed patch markers in {target}")
    target.write_text(reverted, encoding="utf-8")
    return True


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Apply or revert KV-Dive shared-weight /v1/chat/completions hook on llama.cpp-omni."
    )
    parser.add_argument("path", type=Path, help="Path to llama.cpp-omni root or server-omni.cpp")
    parser.add_argument("--revert", action="store_true", help="Revert the hook cleanly")
    parser.add_argument("--check", action="store_true", help="Check whether the hook is applied")
    args = parser.parse_args()

    target = resolve_server_omni_cpp(args.path)
    src = target.read_text(encoding="utf-8")
    if args.check:
        applied = MARKER_BEGIN in src
        print(f"{'APPLIED' if applied else 'NOT_APPLIED'}: {target}")
        return 0 if applied else 1
    if args.revert:
        changed = revert_patch(target)
        print(f"{'Reverted' if changed else 'Already clean'}: {target}")
        return 0
    changed = apply_patch(target)
    print(f"{'Applied' if changed else 'Already applied'}: {target}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
