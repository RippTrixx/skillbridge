---
name: Fix Failing Test
description: Reproduce a failing test, find the cause, propose a minimal patch.
triggers: [test, failing, bug, fix]
---
# Fix Failing Test

1. Run Shell › run_tests and capture the first failure.
2. Read Git › git_diff for recent changes near the failure.
3. Propose the smallest patch and explain why it works.
