# maki-claude-agent

Use your Claude subscription in [maki](https://github.com/tontinton/maki). The plugin adds a "Claude Agent" provider that runs each turn through the official `claude` CLI, while maki keeps its own agent loop and tools.

> maki-claude-agent is not affiliated with or endorsed by Anthropic. It only starts the unmodified Claude Code CLI, which you sign in to yourself with `claude auth login`. The plugin never sees or stores your Claude credentials. Your use is subject to Anthropic's terms, including the usage limits for individual use, and Anthropic can change those terms or how it enforces them at any time. You use this plugin at your own risk. The authors are not responsible for suspended accounts, lost access, usage charges or any other damage.

## Requirements

- maki 0.7.4 or newer
- macOS or Linux, on arm64 or x86_64
- [Claude Code](https://code.claude.com/docs/en/setup) on your PATH, signed in with `claude auth login`

## Install

Add this to `~/.config/maki/init.lua`:

```lua
maki.pack.add({
  { src = "https://github.com/disrupted/maki-claude-agent", version = "stable" },
})
```

Start maki and approve the plugin. It then downloads its helper binary for your platform from the GitHub release and checks it against a hash. Pick a model such as `claude-agent/claude-opus-5-5`.

If you set `provider.allowed_models`, add `"claude-agent/*"`.

## Troubleshooting

Errors show in maki and in its log at `~/.local/logs/maki/maki.log`, as lines starting with `claude-agent`. Start maki with `MAKI_LOG=debug` for more detail.
