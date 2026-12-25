# sass-analyzer

Fast, reliable SCSS language support for VS Code, powered by a hand-written recursive descent parser in Rust.

Built for monorepos and large codebases where existing SCSS extensions slow down or break.

## Why sass-analyzer?

- **Speed** -- parses 1.6 MB of SCSS (Angular Material) in ~25 ms.
- **Accuracy** -- lossless concrete syntax tree preserves every byte. Error recovery isolates problems to the smallest possible region.
- **Monorepo-ready** -- import aliases, load paths, and `node_modules` resolution work out of the box.
- **Lightweight** -- single native binary, no Node.js runtime required at startup.

## Features

### Code intelligence

- **Go to definition** -- jump to variable, function, mixin, and placeholder declarations, across files and `@use`/`@forward` boundaries
- **Find references** -- locate all usages of a symbol across the workspace
- **Rename** -- workspace-wide symbol rename with preview
- **Hover** -- doc comments, parameter signatures, and variable value previews
- **Signature help** -- parameter hints for function calls and `@include`
- **Completions** -- fuzzy-scored suggestions for variables, functions, mixins, CSS properties, and `sass:` built-in modules (`sass:math`, `sass:color`, `sass:list`, `sass:map`, `sass:meta`, `sass:selector`, `sass:string`)

### Navigation

- **Document symbols** -- outline view (Ctrl+Shift+O / Cmd+Shift+O) with all declarations in the current file
- **Workspace symbols** -- search across all SCSS files (Ctrl+T / Cmd+T)
- **Document links** -- clickable `@use`, `@forward`, and `@import` paths, and the `src` of a `<style src="./a.scss">` tag

### Diagnostics & highlighting

- **Real-time diagnostics** -- syntax errors reported as you type, with error recovery that keeps the rest of the file valid
- **Missing stylesheets** -- a `@use`, `@forward` or `@import` whose file cannot be found is reported as Dart Sass reports it
- **Semantic highlighting** -- distinct token colors for variables, functions, mixins, parameters, properties, and placeholder selectors

### Performance

- **Full text sync** -- the server always receives the complete document, eliminating desync issues
- **50 ms debounce** -- batches rapid edits to avoid redundant work (configurable)
- **LRU caching** -- green trees and source texts are evicted under memory pressure

## Settings

| Setting | Default | Description |
|---------|---------|-------------|
| `sass-analyzer.loadPaths` | `[]` | Additional directories for `@use`/`@forward` resolution (relative to workspace root). |
| `sass-analyzer.importAliases` | `{}` | Map of import prefixes to target directories. Arrays map one alias to multiple directories (monorepos). |
| `sass-analyzer.prependImports` | `[]` | Modules implicitly `@use`d in every file (e.g. for Vite `additionalData`). |
| `sass-analyzer.reportUnresolvedImports` | `true` | Report an error on a `@use`, `@forward` or `@import` whose stylesheet cannot be found. Turn off when a custom importer resolves URLs the server cannot. |
| `sass-analyzer.embedded.languages` | `["vue", "svelte", "astro"]` | Languages in whose files the `<style lang="scss">` and `<style lang="sass">` blocks get Sass support. Reload the window to apply a change. |
| `sass-analyzer.embedded.cssCompletions` | `false` | Complete CSS properties and values in those blocks too. Off by default, as the file's own language server completes them. |
| `sass-analyzer.maxFileSize` | `2000000` | Maximum file size in bytes the server will parse. |
| `sass-analyzer.debounceMs` | `50` | Delay in ms before re-parsing after an edit. |
| `sass-analyzer.maxCachedTrees` | `200` | Maximum number of parse trees kept in memory. |
| `sass-analyzer.maxCachedSources` | `200` | Maximum number of source texts kept in memory. |
| `sass-analyzer.server.path` | `""` | Path to a custom `sass-lsp` binary. Leave empty for the bundled binary. |
| `sass-analyzer.trace.server` | `"off"` | Traces communication between VS Code and the server (`"off"`, `"messages"`, `"verbose"`). |

### Monorepo example

```jsonc
// .vscode/settings.json
{
  "sass-analyzer.loadPaths": ["packages/shared/styles"],
  "sass-analyzer.importAliases": {
    "@design-system": ["packages/design-system/src"],
    "@theme": "packages/theme/scss"
  },
  "sass-analyzer.prependImports": ["@design-system/tokens"]
}
```

### Mirroring bundler settings

The server resolves imports the way Dart Sass does on its own. What a bundler adds on top
of that has to be repeated in the editor's settings, or its imports do not resolve:

| Bundler setting | sass-analyzer setting |
|-----------------|-----------------------|
| Vite `css.preprocessorOptions.scss.additionalData`, webpack `sass-loader` `additionalData` | `sass-analyzer.prependImports`: the modules it `@use`s, by a URL that resolves from any file, through an alias or a load path |
| An `@/` alias (Vite or webpack `resolve.alias`) | `sass-analyzer.importAliases`, keyed by the prefix without its `/`: `{ "@": "src" }` |
| Vite `loadPaths`, Angular `stylePreprocessorOptions.includePaths`, `sass-loader` `includePaths` | `sass-analyzer.loadPaths` |

```jsonc
// .vscode/settings.json, for a Vite project
{
  "sass-analyzer.prependImports": ["@/styles/variables"],
  "sass-analyzer.importAliases": { "@": "src" },
  "sass-analyzer.loadPaths": ["src/styles"]
}
```

A bare package URL, as `@use "bootstrap/scss/functions"`, is looked up in `node_modules`.
Where there is none, as with Yarn Plug'n'Play or before `npm install`, the import is
reported as unresolved. If the project's own importer loads such URLs, turn the report off
with `"sass-analyzer.reportUnresolvedImports": false`.

## Vue, Svelte and Astro

Sass in the style blocks of `.vue`, `.svelte` and `.astro` files gets the same support as a
stylesheet: diagnostics, completion, hover, go to definition, references, rename, signature
help, highlights, code actions, inlay hints, document links, call hierarchy and workspace
symbols. Imports resolve from the file's directory, and each block is a module of its own,
as the compilers of these files treat it.

What counts as a Sass block:

| | Vue | Svelte | Astro |
|---|-----|--------|-------|
| Language attribute | `lang="scss"`, `lang="sass"` | `lang`, or `type="text/scss"`, `type="text/sass"` | `lang="scss"`, `lang="sass"` |
| Left alone | | | a `---` frontmatter script, and a `<style is:inline>`, which Astro does not compile |
| Not reported as undefined | `v-bind()` | | |

In all three, a `<style>` with no `lang`, with another language or with a `src` is left
alone, and so is anything in a comment or a `<script>`. A `src` that names a file relative
to the component is a link to that file. Indented Sass that is indented as a whole, as a
formatter may leave it under the tag, is skipped rather than reported as wrongly indented.

### Alongside the Vue, Svelte and Astro extensions

sass-analyzer is meant to run next to the file's own language server (Vue - Official,
Svelte for VS Code, Astro), not in its place. It answers only inside a Sass block, and
leaves to that server what belongs to the whole file:

- **Left to the file's server**: semantic highlighting, the outline, folding and selection
  ranges, and everything in the template and the script.
- **CSS completions** in a block are left to it as well, since it lists properties and
  values already. Only what Sass adds is completed: variables, functions, mixins,
  placeholders, module members and `@use` paths. Without such a server, turn on
  `sass-analyzer.embedded.cssCompletions`.
- **Variables of the same block may be listed twice** in completion, once by each server.
  The file's server knows only the block it is in; the entry from sass-analyzer is the
  one that also covers `@use`d modules.

**Turn off the built-in SCSS validation.** The Vue extension checks the SCSS of a style
block with VS Code's CSS service, so a syntax error there is reported twice, and that
service knows nothing of `sass-analyzer.importAliases` or `prependImports`. It follows the
`scss.validate` setting, which also governs VS Code's own validation of `.scss` files:

```jsonc
// settings.json
{
  "scss.validate": false
}
```

When the Vue extension is installed and the setting is not off, sass-analyzer offers once
to set it.

**Bundler settings apply to blocks as they do to stylesheets**, and matter more here, as a
component rarely imports its variables itself: Vite's `additionalData` maps to
`sass-analyzer.prependImports` and an `@/` alias to `sass-analyzer.importAliases`. See
[Mirroring bundler settings](#mirroring-bundler-settings).

### Other editors

The server is the `sass-lsp` binary, speaking LSP over stdio. It tells a Vue, Svelte or
Astro file by its extension, so an editor only has to send it these files along with the
stylesheets, next to the file's own server. Settings go in the initialization options,
under the names of the table above without the `sass-analyzer.` prefix.

**Neovim** (0.11 or later):

```lua
vim.lsp.config("sass_analyzer", {
  cmd = { "sass-lsp" },
  filetypes = { "scss", "sass", "vue", "svelte", "astro" },
  root_markers = { "package.json", ".git" },
  init_options = {
    importAliases = { ["@"] = "src" },
    prependImports = { "@/styles/variables" },
  },
})
vim.lsp.enable("sass_analyzer")
```

**Helix**, in `languages.toml`. A `language-servers` list replaces the default one, so
keep the servers `hx --health vue` shows and add this one:

```toml
[language-server.sass-analyzer]
command = "sass-lsp"

[[language]]
name = "scss"
language-servers = ["sass-analyzer"]

[[language]]
name = "vue"
language-servers = ["vuels", "sass-analyzer"]

[[language]]
name = "svelte"
language-servers = ["svelteserver", "sass-analyzer"]

[[language]]
name = "astro"
language-servers = ["astro-ls", "sass-analyzer"]
```

**Zed** starts only the language servers an extension registers, and there is no
sass-analyzer extension for Zed yet. One that registers `sass-lsp` has to list `Vue.js`,
`Svelte` and `Astro` among its languages next to `SCSS`; the server is then put beside the
file's own in `settings.json`:

```jsonc
{
  "languages": {
    "Vue.js": { "language_servers": ["sass-analyzer", "..."] }
  }
}
```

`${workspaceFolder}` is expanded by the VS Code extension only. The server takes a relative
`loadPaths` entry or `importAliases` target from the workspace root, so these editors need
no variable for it.

## Architecture

The extension is a thin TypeScript client that spawns `sass-lsp` -- a Rust binary built on `tower-lsp-server`. The server produces a lossless CST via [rowan](https://github.com/rust-analyzer/rowan), following [rust-analyzer's](https://rust-analyzer.github.io/) architecture.

## Development

### Prerequisites

- Rust 1.94+ (`cargo`)
- Node.js 20+ (`npm`)

### Build from source

```sh
# Build the LSP server
cargo build -p sass-lsp

# Install extension dependencies and build
cd editors/code
npm ci
npm run build
```

### Run in VS Code

1. Open `editors/code/` in VS Code
2. Press **F5** to launch the Extension Development Host
3. Open any `.scss` file -- the extension auto-discovers the debug binary at `target/debug/sass-lsp`

## License

MIT
