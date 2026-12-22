# psy-wasm

WASM bindings for compiling PSY source code in-memory.

## Exports

- `init_logging()`
- `compile_source(source: string): string`
- `compile_project(filesJson: string): string`
- `compile_dargo_project(projectJson: string): string`

## `compile_project` input

`filesJson` must use the explicit project format:

```json
{
  "entry": ["main"],
  "method_names": ["main"],
  "files": [
    [["main"], "mod foo;\nfn main() { foo::run(); }"],
    [["foo"], "pub fn run() {}"]
  ]
}
```

`entry` is required.
If the entry file is not `main.psy`, you must provide `method_names`.

The return value is a JSON string with:

- `success`
- `error`
- `error_offset`
- `entry_path`
- `compile_results`
- `abi`

## `compile_dargo_project` input

`projectJson` uses an in-memory dargo workspace format:

```json
{
  "root": "root",
  "method_names": ["main"],
  "packages": [
    {
      "id": "root",
      "manifest": "[package]\nname = \"root\"\ntype = \"bin\"\n",
      "files": {
        "src/main.psy": "fn main() {}"
      },
      "dependencies": {}
    }
  ]
}
```

`root` must match one package `id`.
`files` keys are package-relative logical paths.

## Node smoke test

Build the Node-target package:

```bash
wasm-pack build psy-wasm --target nodejs --dev --out-dir pkg-node
```

Run the included demo:

```bash
cd psy-wasm/demo-node
npm test
```

It validates:

- single-file compile success
- multi-file in-memory project compile success
- parse failure returns `error_offset`
