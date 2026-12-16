<p align="center">
  <img src="img/Hindsight_banner.png" alt="Hindsight" width="100%">
</p>

<p align="center">
  <a href="https://hindsight.mixidthesilly.dev">Website</a> ·
  <a href="https://github.com/MIXIDtheSilly/Hindsight/releases">Download</a> ·
  <a href="https://hindsight.mixidthesilly.dev/docs">Docs</a> ·
  <a href="https://hindsight.mixidthesilly.dev/docs/counting">How it works</a>
</p>

Hindsight is an open-source time tracker for [Hack Club](https://hackclub.com). It counts the
time you spent writing by hand, but also time spent working with an AI agent, only while
you're actually paying attention to it!

Meet Byte, our little fella. He hangs out in your tray, and every so often, while your agent is
off doing its thing and you've gone quiet, he'll pop up and ask what it's up to. Answer him and
your time keeps ticking. Wander off to make a sandwich, or scroll your phone while the agent
writes the whole project, and the clock stops. Doesn't matter how long the agent keeps going.

## What it works with

Claude Code, Codex, Cursor, Antigravity, OpenCode, Zed and VS Code. The installer hooks into
whichever of these you already have.

## Install

Grab the installer for Windows, macOS or Linux from
[Releases](https://github.com/MIXIDtheSilly/Hindsight/releases) and run it. Byte handles the
rest: you sign in with Hack Club, he connects your tools, and you're done. After that it keeps
itself up to date. If you want the details, they're in [the install guide](https://hindsight.mixidthesilly.dev/docs/getting-started/install).

## Privacy

Hindsight never stores your prompts or your code. It keeps timings, lengths, line counts and
hashes, and the counting happens on the server so nobody can just report extra hours. The one
exception is what you type to Byte yourself: it's yours to read back, and Hindsight's
reviewers can open it only when checking activity that looks forged. Your stats stay private
unless you make them public. [The privacy docs](https://hindsight.mixidthesilly.dev/docs/privacy) have the full list of what's
recorded, what gets uploaded and who can see it.

## More

- [How time is counted](https://hindsight.mixidthesilly.dev/docs/counting): the rules, the dashboard, and how the pieces fit together
- [Privacy](https://hindsight.mixidthesilly.dev/docs/privacy): what's recorded, what's uploaded, who can see it
- [Development](https://hindsight.mixidthesilly.dev/docs/developers/run-locally): running the server, daemon and app locally
- [Contributing](CONTRIBUTING.md)
- [Self-hosting](https://hindsight.mixidthesilly.dev/docs/developers/self-hosting)
- [Review API](https://hindsight.mixidthesilly.dev/docs/developers/api/review-api): for YSWS programs and review tools reading tracked time
- [Sign in with Hindsight](https://hindsight.mixidthesilly.dev/docs/developers/api/oauth): OAuth for program sites

## License

[GNU AGPLv3](LICENSE)
