# Models

`wally models list --local` is the live local list. `wally models list --cloud`
reads the live hosted catalogue (`GET /v1/models` and `GET /v1/models/catalog`)
for your signed-in account, and `--all` shows both.

### Cloud

Hosted models are fetched live from the console — `wally` does not hard-code the
hosted lineup. Every public hosted model runs with zero data retention (prompts
and outputs are not stored).

The current public lineup (prices per million tokens in US dollars, from
`GET /v1/models`):

| Id | Name | Context / max out | Input / output / cached ($/1M) |
|---|---|---:|---:|
| `deepseek-v4-flash-0731` | DeepSeek V4 Flash 0731 | 1,048,576 / 65,536 | $0.293 / $0.88 / $0.0093 |
| `deepseek-v4-pro-fast` | DeepSeek V4 Pro (Fast) | 1,048,576 / 65,536 | $1.68 / $3.38 / $0.14 |
| `deepseek-v4.1-flash` | DeepSeek V4.1 Flash | 1,048,576 / 65,536 | $0.275 / $1.20 / $0.006 |
| `deepseek-v4.1-flash-1017` | DeepSeek V4.1 Flash 1017 | 1,048,576 / 65,536 | $0.195 / $1.00 / $0.006 |
| `deepseek-v4.1-flash-1017-uncensored` | DeepSeek V4.1 Flash 1017 Uncensored | 262,144 / 131,072 | $0.23 / $0.90 / $0.0225 |
| `deepseek-v4.1-flash-1214` | DeepSeek V4.1 Flash 1214 | 1,048,576 / 65,536 | $0.375 / $1.50 / $0.008 |
| `deepseek-v4.1-flash-fast` | DeepSeek V4.1 Flash (Fast) | 1,048,576 / 65,536 | $0.275 / $1.20 / $0.006 |
| `deepseek-v4.1-flash-uncensored` | DeepSeek V4.1 Flash Uncensored | 262,144 / 131,072 | $0.23 / $0.90 / $0.0225 |
| `ergo-1.0` | Ergo 1.0 | 1,000,000 / 65,536 | $1.10 / $3.30 / $0.033 |
| `glm-5.3-fast` | GLM-5.3 (Fast) | 1,048,576 / 131,072 | $1.40 / $4.40 / $0.26 |
| `glm-5.3-flash` | GLM-5.3 Flash | 1,048,576 / 131,072 | $0.15 / $0.50 / $0.03 |
| `kimi-k3` | Kimi K3 | 1,048,576 / 65,536 | $2.925 / $15.00 / $0.30 |
| `kimi-k3.1-pro` | Kimi K3.1 Pro | 1,048,576 / 65,536 | $2.50 / $12.50 / $0.25 |
| `minimax-m3` | MiniMax M3 | 524,287 / 131,072 | $0.30 / $1.20 / $0.06 |
| `minimax-m3.1-flash` | MiniMax M3.1 Flash | 1,000,000 / 131,072 | $0.16 / $0.64 / $0.016 |

`deepseek-v4.1-flash-1017-uncensored` is an alias for
`deepseek-v4.1-flash-uncensored`; both are open to every Wally account. Treat
`wally models list --cloud` or `GET /v1/models` as authoritative for your
account.

### Local

This table groups local models by publisher; the id you pull depends on the engine
you want:

- `wally models pull <id>`: the llama.cpp / GGUF build (macOS, Windows x64, Linux).
- `wally models pull mlx-<id>`: the MLX build (Apple Silicon only).

MLX builds exist on Apple Silicon only; on any other platform they are hidden
from the catalog. The short aliases (`qwen3`, `llama3.2`, `smollm2`, …) still
resolve.

There are no Apple Neural Engine (`ane-<id>`) rows in this release. The NeuRT
engine that runs them is a private overlay, not in the public kit, and the
published Core ML repos hold directory trees rather than a downloadable
archive. The rows are commented out in `src/catalog/catalog.rs` under
`TEMP(ane-cut)` and come back together with real artifacts.

### Language

| Org | Families | Pull |
|---|---|---|
| [Alibaba Qwen](https://huggingface.co/Qwen) | Qwen3, Qwen3.8 | `qwen3-0.6b`, `mlx-qwen3-0.6b` |
| [Meta](https://huggingface.co/meta-llama) | Llama 3.2 | `llama-3.2-3b`, `mlx-llama3.2` |
| [Google](https://huggingface.co/google) | Gemma 4 | `gemma-4-e2b`, `mlx-gemma-4-e2b` |
| [Hugging Face](https://huggingface.co/HuggingFaceTB) | SmolLM2 | `smollm2-135m` |
| [Liquid AI](https://huggingface.co/LiquidAI) | LFM2.5 | `lfm2.5-230m`, `lfm2.5-350m`, `lfm2.5-1.2b`, `lfm2.5-2.6b` |
| [IBM](https://huggingface.co/ibm-granite) | Granite 4.1, Granite 4.2 | `granite-4.1-3b`, `granite-4.2-8b` |
| [NVIDIA](https://huggingface.co/nvidia) | Nemotron | `mlx-nemotron-nano` |
| [PrismML](https://huggingface.co/prism-ml) | Bonsai, Ternary-Bonsai | `bonsai-1.7b`, `mlx-bonsai-1.7b` |
| [DeepGrove](https://huggingface.co/deepgrove) | Maple Preview | `maple-preview`, `mlx-maple-preview` |

### Decisions

Decision models return label probabilities rather than generated text. Use
`wally decisions` (alias `wally decide`), not `wally run` or a coding harness.
It supports yes/no (`--ask`), choices (`--choice`) and ordered levels
(`--score`); `wally decisions --help` shows the request-file and JSON forms.
`--image FILE` (repeatable, up to 8) adds PNG, JPEG or WebP images on the
hosted path only, for a model that takes them. On macOS a HEIC photo is
converted to JPEG first; elsewhere it is refused.

`eve` is the hosted decision model and the default, so `-m` is optional. These
local checkpoints run the same questions on-device:

| Id | Backend | Pull |
|---|---|---|
| `clef-flash-9b` | llama.cpp (Q4_K_M) | `wally models pull clef-flash-9b` |
| `clef-flash-mlx` | MLX (Apple) | `wally models pull clef-flash-mlx` |
| `pplx-decider-4b-gguf` | llama.cpp (Q4_K_M), text only | `wally models pull pplx-decider-4b-gguf` |

`wally decisions --local -m <id>` forces the local path and never touches the
network; a bare `-m <local id>` selects it automatically. On Apple, MLX
scoring needs the Swift runtime release that carries the decision callback;
the GGUF row runs on every kit today.
