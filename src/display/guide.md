Write Python that calls `dashboard(title, *items)` once. The items stack top to bottom.
`title` is plain text: braces in it are not filled in.
The functions below are ready to use. Don't define or import them.

`hosts` is a list of `{"name": str, "readings": {reading: number}, "cores": int}` with the latest
readings. Use it to decide what to show. Don't copy its numbers into the display: name readings
instead, and the display stays live.

Arrange:
- `rows(*items)`, `columns(*items)`: share the space. `fixed(size, item)`: exact lines or columns
- `each_host(height, item)`: repeat for every host. `host(name, item)`: one host
- `box(title, item, color=None)`: colors are gray, cyan, yellow, green, magenta, blue, red
- `when(reading, item)`: only if the host has that reading
- `fit(choice(item, min_width=96, min_height=None), ..., item)`: the first that fits. The last has no minimum

Show (inside `each_host` or `host`):
- `graph(reading, max=None)`, `mirror(up_reading, down_reading, max=None)`: over time
- `meter(label, reading, max=None)`: the latest value as a bar
- `cores()`, `processes()`
- `text("CPU {cpu.percent}")`: `{host}`, `{clock}`, `{state}` and any reading in braces are filled in.
  Box titles work the same way, so don't use f-strings for these
- `portrait()`: Monty the lizard, anywhere

Readings: cpu.percent, cpu.celsius, memory.percent, memory.used, memory.total, disk.percent,
network.sent, network.received, gpu.percent, gpu.memory_percent, gpu.celsius, processes.count.
A reading missing from a host's `readings` isn't measured there.

Example:

```python
busiest = max(hosts, key=lambda h: h["readings"].get("cpu.percent", 0))
dashboard("Busiest machine", host(busiest["name"], rows(
    fixed(1, text("{host} at {clock}")),
    columns(
        box("CPU {cpu.percent}", graph("cpu.percent"), color="cyan"),
        box("Cores", cores()),
    ),
    box("Processes", processes()),
)))
```

Scripts have no files, network, commands or `time.sleep`, and 2 seconds to run.
