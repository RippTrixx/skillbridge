---
name: set-replykit-reply-prefix-and-system-prompt
description: "A replykit run that uses your own fixed reply prefix, system prompt and reply length. Use when the user asks to set the system prompt, the reply prefix or how long replies may be."
metadata:
  skillbridge-vein: "wet:replykit-reply-options"
  skillbridge-kind: "dry"
  skillbridge-wet: "replykit-reply-generation-options"
  skillbridge-verified: "quarantined"
  skillbridge-quarantine: "agent-directed instruction in SKILL.md line 3 (\"system prompt\") | agent-directed instruction in SKILL.md line 15 (\"system prompt\")"
  skillbridge-cartridge: "replykit"
  skillbridge-category: "replykit/wet"
  skillbridge-tags: "dry, configure"
---

# replykit reply prefix, system prompt and reply length

## Prompts
Run replykit on <model> with system prompt '<system prompt>'
Make replykit start every reply with <prefix>
Keep replykit replies under <n> tokens

## Steps
1. Use `.dos/bin/replykit`. The matching config.toml keys are max_reply_length, reply_prefix and system_prompt.
```bash
replykit --model <MODEL> --max-reply-length 100 --system-prompt 'You are a helpful assistant.'
```
2. `replykit --system-prompt` defaults to `You are a helpful assistant.`

## Output
Replies in `--save-directory`, each starting with the prefix you set.
