local opts = maki.api.register_options({
  sidecar = { default = "", desc = "Path to a local sidecar build. Empty uses the release binary." },
})

require("claude_agent").setup(opts)
