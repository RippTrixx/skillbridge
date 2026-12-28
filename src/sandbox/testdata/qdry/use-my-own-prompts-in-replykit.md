---
name: use-my-own-prompts-in-replykit
description: "replykit using prompts you choose: a plain text file with one prompt per line or a local dataset directory. You can slice them, add a prefix, suffix or system_prompt. Use when the user asks to use their own prompts or a local txt file of prompts."
metadata:
  skillbridge-vein: "wet:replykit-custom-prompts"
  skillbridge-kind: "dry"
  skillbridge-wet: "replykit-custom-prompts"
  skillbridge-verified: "quarantined"
  skillbridge-quarantine: "agent-directed instruction in SKILL.md line 19 (\"system prompt\")"
  skillbridge-cartridge: "replykit"
  skillbridge-category: "replykit/wet"
  skillbridge-tags: "dry, setup"
---

# Use my own prompts in replykit

## Prompts
Use my file <prompts.txt> as the prompts for replykit on <model>
Only use the first <n> prompts from <file> in replykit
Add the prefix <prefix> and system prompt <system-prompt> to replykit's prompts

## Steps
1. Plain text file with one prompt per line. Empty lines are skipped:
```toml
[prompts]
dataset = "prompts/mine.txt"
split = "[:100]"
prefix = "Answer: "
system_prompt = "You are a terse assistant."
```
2. Optional fields: `prefix`, `suffix`, and `system_prompt` (overrides the global system_prompt).
3. Run:
```bash
replykit --model <model>
```

## Output
replykit loads the prompts from your file, sliced by `split` and wrapped with any prefix, suffix and system_prompt.
