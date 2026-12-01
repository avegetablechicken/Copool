# Provider icons

`sub2api.svg` and `cliproxyapi.svg` are copied unchanged from
`../OpenQuota/src/assets/provider-icons/` (OpenQuota checkout revision
`eb4c26840f438e378118bcfa0f103efcdc3788a5`). The MIT license is reproduced
in `OpenQuota-LICENSE.txt`.

These transparent outline marks are rendered as CSS masks, using OpenQuota's
colors from `src/lib/providerIconPaths.ts`: Sub2api `#39D9E7`, CLIProxyAPI
`#9A6B45`. They have no theme-specific background and work on either theme.
All resources are bundled locally; rendering makes no remote requests.

Upstream application marks (Codex, Claude, Antigravity and Grok) reuse the
existing pool icons. Shared CLIProxyAPI entries have no single upstream mark.
