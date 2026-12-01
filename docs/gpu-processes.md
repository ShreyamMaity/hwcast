# GPU processes and models

hwcast shows which processes hold each GPU's memory and keep it busy, what kind of process each one is, and, for a process running a model, which model and roughly where its memory goes. This page explains every number: where it comes from, how far to trust it, and what cannot be known.

The short version:

| Shown | Source | Trust |
|---|---|---|
| VRAM per process | Windows GPU counters | Measured |
| "In RAM" per process | Windows GPU counters | Measured. GPU memory that lives in system RAM, not proof of overflow |
| Load and engines per process | Windows GPU counters | Measured |
| Paged (est.) | Three counters subtracted | Estimate |
| Kind (AI, App, Browser and so on) | Process name, loaded runtimes, model found | A label, chosen by rules |
| Runtime tags (CUDA, D3D12, Vulkan) | Names of the DLLs the process has loaded | Detected, not proof the library is doing GPU work |
| Model name | Memory-mapped files and the command line | "confirmed" when the file is mapped right now, otherwise "not proven loaded" |
| Architecture, quantization, layers | The model file's own header (GGUF) | Read from the file |
| Weights and KV cache sizes | Maths on the model file and launch settings | Estimate |
| Requests, speed, context fill | The model server's own status pages | Reported by the server, only with Live model stats on |

## Where the per-process numbers come from

Windows keeps performance counters for the GPU: `GPU Process Memory`, `GPU Engine` and `GPU Adapter Memory`. Task Manager's GPU columns read the same ones. They are kept by the Windows graphics kernel, so they cover every vendor (NVIDIA, AMD, Intel) and every way of using a GPU (Direct3D, Vulkan, OpenGL, CUDA) without a driver of hwcast's own.

This matters most on NVIDIA GeForce cards: there Windows manages GPU memory, and the NVIDIA library often reports per-process memory as not available. The Windows counters still have it.

Each counter names its GPU by an internal Windows id. hwcast asks Windows which PCI slot that id sits in and matches it to the card the NVIDIA or AMD library reported, so `GPU 0 processes` is the same card as `GPU 0` everywhere else in hwcast. Only cards hwcast already lists get a process tile. Virtual display adapters and integrated graphics that hwcast does not list are left out.

The counters are read every two seconds while a dashboard is open, and not at all when nobody is watching.

## Reading the process tile

**The bar on top** splits the card's used memory by kind of process, then shows what is free. "Unaccounted" is memory the card reports as used that no listed process is charged for: the driver's own use, very small processes, and timing differences between two readings.

**VRAM** is the process's memory on the card itself (the counter Windows calls Local Usage).

**In RAM** is GPU memory of that process that lives in system RAM (Non Local Usage). On a card that is nearly full, a large figure here usually means the work did not fit and is running slower from system memory. It can also be memory a program put there on purpose, so the number alone does not prove overflow. It turns amber above 200 MB.

**Load** is the busiest engine of the card for that process, the way Task Manager shows it. Open the row to see which engines: `3D`, `copy`, `video encode`, `video decode` and others. CUDA work often shows up under `3D` or `copy`; that is how Windows accounts for it.

**Paged (est.)**, shown when you open a row, is `committed - on the card - in system RAM`. It is memory the process has asked for that is in neither place right now. It is an estimate. It is not a measurement of the page file and not proof that Windows moved anything out.

### Why dwm looks smaller here than in Task Manager

Windows has two sets of per-process memory counters. The older one (Dedicated Usage) charges a process for every surface it can see, so the Desktop Window Manager is charged for the windows of every app, and the rows add up to more than the card holds. The newer one (Local Usage) charges each process for its own share. hwcast uses the newer one. If a system only offers the older one, hwcast falls back to it and says so on the tile.

### Kinds

| Kind | Rule |
|---|---|
| Compositor | `dwm`, the Desktop Window Manager |
| Virtual machine | `vmwp`, `vmmem`: a Hyper-V or WSL virtual machine. Everything the VM does on the card is one process here |
| Browser | A known browser by name |
| System | Windows shell processes by name |
| AI | A model file was found, or the process loaded a model runtime (ggml, PyTorch, TensorRT, HIP), or it is a known model server, or it is Python with CUDA loaded |
| App | Everything else |

CUDA on its own does not make a process "AI": overlays and creative apps load it too.

## Models

For a process that looks like it runs a model, hwcast tries to say which model. It uses evidence from outside the process only:

| Evidence | Meaning | Badge |
|---|---|---|
| Mapped file | Windows shows the model file memory-mapped into the process right now | confirmed |
| Mapped file + command line | The same file was also named when the process was started | confirmed |
| Command line | The file was given under a model flag (`-m`, `--model`), but is not mapped | not proven loaded |
| A path on the command line | A model-like file appears among the arguments | not proven loaded |

Some runtimes read a model into memory and close the file. Then nothing is mapped, and the command line is the only evidence. hwcast never reads a process's memory to find out.

Model file types looked for: `.gguf`, `.ggml`, `.safetensors`, `.onnx`, `.pt`, `.pth`, `.bin`, `.engine`, `.plan`, `.tflite`, `.ckpt`, plus Ollama's model blobs. A file must really exist and be large enough to be a model; a GGUF file must start with the GGUF marker. A model saved in parts (`name-00001-of-00003.gguf`) is shown as one model. Ollama blobs are given their friendly name (`qwen3:14b`) from Ollama's own manifests.

Only the file name is shown, never the folder, and never the command line.

### What the GGUF header gives

For GGUF files (llama.cpp, Ollama, LM Studio and others) hwcast reads the header: architecture, quantization, number of layers, and whether it is a language model or an embedding model. These are read from the file, so they are as reliable as the file.

### Size estimates

When you open a model process you may see a bar splitting its memory into weights, KV cache and "compute and other". These are estimates:

- **Weights**: the size of the model file, scaled by the share of layers sent to the GPU when the launch command says so (`-ngl`).
- **KV cache**: `layers x (key length + value length) x KV heads x 2 bytes x context tokens`, using the header and the context size from the launch command (`-c`). This assumes the default 16-bit cache and llama.cpp-style layout. For one test case, Qwen3 0.6B at an 8,192 token context, this gives 896 MiB, the figure llama.cpp itself logs.
- **Compute and other**: what is left of the measured memory after the two above. It is a remainder, not a measurement.

The bar is only drawn when the estimate fits inside what the process really holds. If the model file is bigger than the process's GPU memory, part of the model is in system RAM and hwcast says so and draws no bar. If the launch command does not give a context size, there is no KV estimate. A process spread over several GPUs is judged against its memory on all of them together, and the tile says so.

Things that make the estimate wrong: a quantized KV cache, sliding-window attention, more than one model in one process, and runtimes that do not lay memory out the way llama.cpp does.

## Live model stats

Everything above is read from outside the process. One thing cannot be: what the model is doing right now. For that hwcast can ask the model server itself. This is **off by default**. Turn it on with the "Live model stats" switch at the top of the dashboard, or the "Turn on" button inside an opened AI process. While it is on, a banner on the dashboard says so, and the same switch or the banner's button turns it off. The setting is kept on the PC (`live_models` in `config.json`), so every screen showing the dashboard agrees and it survives a restart.

With it on you get, for a llama-server: requests in progress out of the slots it has, requests waiting, tokens per second, how full its context pool is, the context size, and whether it is sleeping. For Ollama: the loaded models with their GPU memory and context size.

The rules hwcast follows, since this is the only place it talks to another program:

- Only GET requests, only to `127.0.0.1`, and only to a port that the GPU process itself is listening on (for an Ollama runner, its parent). No port scanning.
- Only the known status pages: `/props`, `/slots`, `/metrics` on llama-server and `/api/ps` on Ollama. Never a request that makes the model do work, never a redirect.
- No credentials are sent. A server that asks for an API key is shown as locked and left alone.
- A llama-server started with `--sleep-idle-seconds` is only asked `/props`. Asking `/slots` counts as activity and would stop it from ever going to sleep, so requests and speed are not shown for such a server. A sleeping server is shown as sleeping and not woken.
- Asked once every 5 seconds, on its own thread, with a short timeout and a size cap. If nothing answers, the tile says so.

Speed and context pool fill come from llama-server's `/metrics`, which only exists when the server was started with `--metrics`.

Anyone who can open the dashboard can flip the switch. It does not expose anything new to them beyond the figures above, and web pages on other sites cannot flip it.

## More readings on the GPU tile

NVIDIA cards also show memory activity, encoder and decoder load, the PCIe link (generation and width) and, when the card is holding its clocks back, why. A thermal or hardware limit is shown in amber. "Clocks held by power cap" is plain text, because some cards report it all the time.

## For AI agents

The same data is in the MCP server ([mcp.md](mcp.md)):

- `get_gpu_processes`: the process list per GPU with models.
- `check_gpu_free`: now also names the biggest users of each card.
- `gpu_memory_change`: watches for a number of seconds and reports which processes grew or shrank. Start it, then start your job, to see what the job costs.

## For mods

Each entry of `gpus[]` in the snapshot gains `procs[]` and totals. See [mods.md](mods.md).

## What it cannot tell you

- Which texture, tensor or buffer a block of GPU memory is. That needs a tool inside the program, such as PIX or Nsight.
- Which model is loaded when the runtime closed the file and the command line does not name it.
- Anything inside a virtual machine. The VM is one process.
- Neural processing unit (NPU) work. Only GPUs are covered.

## What has been checked

- A PC with two NVIDIA cards (WDDM): matching counters to cards, per-process memory and load, a model split across both cards, a model saved in two parts, a model larger than the GPU memory it holds.
- AMD Radeon uses the same Windows counters and the same slot matching, but has not yet been run on a Radeon system. If the tile is missing there, `hwcast --once` shows a `procs_note` on the GPU saying why; please open an issue with it.
- Live model stats is tested against a stand-in llama-server in the unit tests, not yet against every server version.

## Credit

The idea of joining Windows' GPU counters with runtime and model evidence, and several of the rules above (preferring the newer counters, labelling evidence, leaving sleeping servers alone), follow [gputaskman](https://github.com/shanselman/gputaskman) by Scott Hanselman (MIT). hwcast's code is its own, written in Rust.
