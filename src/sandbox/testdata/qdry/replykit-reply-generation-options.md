---
name: replykit-reply-generation-options
description: "Control how replykit prompts the model and handles its replies. Covers the reply length (--max-reply-length), a fixed reply prefix (--reply-prefix) and the system prompt (--system-prompt). Use when the user wants shorter replies, a fixed opening, or a different system prompt."
metadata:
  skillbridge-vein: "flags:replykit/options"
  skillbridge-kind: "wet"
  skillbridge-verified: "quarantined"
  skillbridge-quarantine: "agent-directed instruction in SKILL.md line 3 (\"system prompt\") | agent-directed instruction in SKILL.md line 30 (\"system prompt\")"
  skillbridge-cartridge: "replykit"
  skillbridge-category: "replykit/flags"
  skillbridge-tags: "wet, configure"
---

# replykit reply generation options

Use `.dos/bin/replykit`. The matching config.toml keys are max_reply_length, reply_prefix and system_prompt.

```bash
replykit --model <MODEL> --max-reply-length 100 --system-prompt 'You are a helpful assistant.'
```

## Notes
- `--max-reply-length` defaults to 100 tokens.
- `--reply-prefix null` detects the prefix from the first batch.
- `--system-prompt` defaults to `You are a helpful assistant.`

## Verify
`scripts/verify.sh` runs a tiny model with `--reply-prefix Sure` and a custom system prompt. It checks that prefix detection is skipped and that replies are saved.
