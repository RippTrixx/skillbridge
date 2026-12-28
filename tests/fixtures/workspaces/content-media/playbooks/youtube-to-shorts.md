---
name: YouTube to Shorts
description: Cut vertical Shorts from a long YouTube video, ranked by audience retention.
triggers: [youtube, shorts, short, vertical, clip, clips]
---
# YouTube to Shorts

## Inputs
- Source video URL or file in the Project Library
- Number of shorts (default 3)

## Steps
1. Download the source with Web Browser › download_video.
2. Probe it with Video Engine › probe_media; read the transcript and retention peaks.
3. Pick the strongest hooks: 30–60 s, starts on a complete sentence, ends on a payoff.
4. Cut each with Video Engine › cut_clip, then reframe_vertical (9:16, auto-center).
5. Extract audio, generate captions with Caption Formatter.
6. Save to the Project Library; queue drafts with Social Publisher (draft mode only).

## Rules
- Never publish; drafts only.
- Keep the first 2 seconds as the hook.
