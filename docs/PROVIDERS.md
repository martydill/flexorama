# LLM Providers

Choose a provider with `--provider <name>`, in the setup wizard (`flexorama --setup`), or with
`provider = "<name>"` in `config.toml`. Switching provider also switches the default base URL,
model and API-key variable. `/provider` shows what is active; `/model` lists and switches models.

| Provider | `--provider` | API key variable | Base URL variable (default) | Default model |
| --- | --- | --- | --- | --- |
| Anthropic | `anthropic` (default) | `ANTHROPIC_AUTH_TOKEN` | `ANTHROPIC_BASE_URL` (`https://api.anthropic.com/v1`) | `claude-opus-5` |
| Google Gemini | `gemini` | `GEMINI_API_KEY`, then `GOOGLE_API_KEY` | `GEMINI_BASE_URL` (`https://generativelanguage.googleapis.com/v1beta`) | `gemini-flash-latest` |
| Mistral | `mistral` | `MISTRAL_API_KEY` | `MISTRAL_BASE_URL` (`https://api.mistral.ai/v1`) | `mistral-medium-latest` |
| OpenAI | `openai` | `OPENAI_API_KEY` | `OPENAI_BASE_URL` (`https://api.openai.com/v1`) | `gpt-6-astra` |
| OpenRouter | `openrouter` | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL` (`https://openrouter.ai/api/v1`) | `anthropic/claude-opus-5` |
| Z.ai | `z.ai` | `ZAI_API_KEY` | `ZAI_BASE_URL` (`https://api.z.ai/api/anthropic`) | `glm-5.3` |
| Ollama (local) | `ollama` | `OLLAMA_API_KEY` (optional) | `OLLAMA_BASE_URL` (`http://localhost:11434`) | `qwen3:8b` |

`-k/--api-key` overrides the environment variable. Keys are never saved to `config.toml`;
keep them in your shell environment or an untracked `.env` file.

```bash
export GEMINI_API_KEY=...
flexorama --provider gemini --model gemini-2.5-pro -m "hello"
```

## Reasoning effort

`--effort low|medium|high`, `/effort`, or `effort = "..."` in the config sets how much the model
reasons before answering, on providers and models that support it. The default is `medium`.

## Provider notes

- **Tool calls** work on every provider; Flexorama maps its tool definitions to each API's
  function-calling format.
- **Images** are converted to each API's format (Anthropic image blocks, OpenAI/Mistral data
  URLs, Gemini inline data, Ollama `images`). The model itself must accept images.
- **Mistral** uses the OpenAI-compatible API.
- **OpenRouter** fetches its model list from the API when a key is set, and otherwise falls back
  to a built-in list.
- **Ollama** needs a running Ollama server; local models can take minutes to answer, which the
  10-minute idle read timeout allows for.

## Network behaviour

All providers share one HTTP client: 30 s connect timeout and 10 min idle read timeout (not a
total limit, so long streams are fine). Rate limits, overloaded responses, timeouts and refused
connections are retried with exponential backoff. Implementation details are in
[DEVELOPMENT.md](DEVELOPMENT.md#provider-transport-layer).
