# Swarm request cost

`swarm list` prices each recorded attempt using the serving model and its reported token counters. Metered totals use token rates and are not invoice totals. OAuth (ChatGPT and Claude) and OpenCode Go show a separate **API-equivalent estimate (not billed)**. The worker's optional cost limit counts both totals and refuses further requests when an attempt cannot be priced. It does not change provider billing.

| Model or route | Rate source | Input / cache read / output (USD per million tokens) |
| --- | --- | --- |
| GPT-6.2 Sol | [OpenAI API](https://developers.openai.com/api/docs/models/gpt-6.2-sol) | 2 / 0.10 / 10 |
| GPT-6.1 Terra | [OpenAI API](https://developers.openai.com/api/docs/models/gpt-6.1-terra) | 1 / 0.05 / 5 |
| GPT-6 Luna | [OpenAI API](https://developers.openai.com/api/docs/models/gpt-6-luna) | 0.10 / 0.01 / 0.50 |
| Claude Opus 5.5 | [Claude API](https://platform.claude.com/docs/en/about-claude/pricing) | 4 / 0.20 / 20 |
| Claude Sonnet 5.5 | [Claude API](https://platform.claude.com/docs/en/about-claude/pricing) | 2 / 0.10 / 10 |
| Claude Haiku 5.5 | [Claude API](https://platform.claude.com/docs/en/about-claude/pricing) | 0.10 / 0.01 / 0.50 (5× over 100k input) |
| DeepSeek V4.1 Flash on Go | [OpenCode Go catalog](https://opencode.ai/inference/go/v1/models) | 0.15 / 0.003 / 0.60 (2× at published peak times) |
| DeepSeek V4 Pro on Go | [OpenCode Go catalog](https://opencode.ai/inference/go/v1/models) | 0.66 / 0.022 / 1.98 (2× at published peak times) |

These are standard short-context rates, verified December 6, 2026. The calculator uses reported tiers and published long-context rates where supported. It separates writes from [OpenAI's inclusive input](https://developers.openai.com/api/docs/guides/prompt-caching) and adds them to [Claude's uncached input](https://platform.claude.com/docs/en/about-claude/pricing#prompt-caching). Longer TTLs use the wire breakdown when reported. [OpenAI reasoning](https://developers.openai.com/api/docs/guides/token-counting) and [Claude thinking](https://platform.claude.com/docs/en/docs/build-with-claude/extended-thinking) are part of billed output tokens, not another charge.

The estimate excludes non-token fees, taxes, private agreements, and credits. A reported usage record that has no matching rate is unpriced, not free. A sent attempt with no reported usage stays unknown. Previously stored aggregate totals cannot be repriced without per-attempt serving identity and usage.
