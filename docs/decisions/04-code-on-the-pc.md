# 4. How an app's code runs on a PC

**Decided:** `client fn` and every `{...}` become WebAssembly, run by Wasmtime with a limit on
time and memory. The module has no memory of its own. It passes values as numbers into a
table, which lasts for one call.

The server runs the same module, so both ends always work out the same result. An app can't
reach the files, the network or other apps of the PC.
