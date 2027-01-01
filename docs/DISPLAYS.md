# Monitoring displays

`gila monitor` shows a full-screen view of this machine. What it draws comes
from a display file: JSON that says which readings to show and where.

```bash
gila monitor                         # this machine, with the built-in Summary
gila monitor --replay                # five made-up machines
gila monitor --display disks.json    # your own display
gila monitor --print 180x50          # print one screen as text
```

Press q or Esc to leave.

A display names readings and never holds values, so it always shows current
data. Anything that wasn't measured shows as `--` or `n/a`. A measured zero
shows as `0`.

## Example

```json
{
  "format": "gila-display/1",
  "title": "CPU and network",
  "show": {"each_host": {"height": 10, "show": {"columns": [
    {"box": {"title": "{host} CPU {cpu.percent}", "color": "cyan",
      "show": {"graph": {"data": "cpu.percent"}}}},
    {"box": {"title": "sent {network.sent}, received {network.received}",
      "show": {"mirror": {"up": "network.sent", "down": "network.received"}}}}
  ]}}}
}
```

[summary.json](../src/display/summary.json) is the built-in display in the same
format.

## Arranging

| Node | What it does |
|---|---|
| `{"rows": [...]}` | Stacks nodes, sharing the height |
| `{"columns": [...]}` | Puts nodes side by side, sharing the width |
| `{"fixed": {"size": 3, "show": ...}}` | Takes exactly that many lines in `rows`, or columns in `columns` |
| `{"fit": [{"min_width": 96, "show": ...}, {"show": ...}]}` | Uses the first choice that fits. Choices can also set `min_height` or `min_height_per_host`. The last one can't set a minimum |
| `{"each_host": {"height": 6, "show": ...}}` | Repeats a node for every host |
| `{"host": {"name": "build", "show": ...}}` | Shows one host |
| `{"when": {"has": "gpu.percent", "show": ...}}` | Leaves the node out if the host lacks that reading |
| `{"box": {"title": "...", "color": "cyan", "show": ...}}` | Draws a border. Colors are `gray`, `cyan`, `yellow`, `green`, `magenta`, `blue` and `red` |

## Showing

Everything here except plain text and `portrait` needs a host around it.

| Node | What it shows |
|---|---|
| `{"text": "..."}` | Text. `{host}`, `{clock}`, `{state}` and any reading in braces are filled in |
| `{"graph": {"data": "cpu.percent", "max": 100}}` | One reading over time |
| `{"mirror": {"up": "...", "down": "..."}}` | Two readings over time, growing away from the middle |
| `{"meter": {"label": "CPU", "data": "cpu.percent"}}` | The latest reading as a bar |
| `{"cores": {}}` | A short graph for each CPU core |
| `{"processes": {}}` | Processes, busiest first |
| `{"portrait": {}}` | Monty |

`max` is the value at the top. Without it, percentages use 100 and other
readings use the highest value on the graph.

## Readings

`cpu.percent`, `cpu.celsius`, `memory.percent`, `memory.used`, `memory.total`,
`disk.percent` (the fullest disk), `network.sent`, `network.received`,
`gpu.percent`, `gpu.memory_percent`, `gpu.celsius` and `processes.count`.

gila doesn't read GPUs or temperatures on your machine yet, so those show only
in the replay.

## Displays an agent writes

In `gila code`, the model can write a display to suit what it is watching. It
writes Python, which runs in [Monty](https://github.com/pydantic/monty), a
Python interpreter that gives scripts no files, network, commands or environment
variables. Each script gets its own process, 2 seconds and 64 MB.

Release packages include Monty. If you built gila yourself, install it once:

```bash
pip install pydantic-monty-runtime==1.7.0
```

gila looks for `monty` in `GILA_MONTY`, then in `tools` beside its own program,
then on `PATH`. Without it, the built-in display and display files still work.

Open `gila monitor --follow` in another pane to see what the model puts up. A
display that fails never replaces the one on screen.

Displays that worked are kept in `displays` under `GILA_HOME`, up to 100. Only
the script and the situation it was written for are kept, not readings. The
model can find one and use it again, and it is told if this machine lacks a
reading the display graphs.

```bash
gila display list
gila display show <id>
gila display run mine.py        # a script of your own
gila display back
gila display pin                # the model can't change the screen
gila display unpin
gila display script <id>
gila display rename <id> "Disks"
gila display delete <id>
```

The model can change the screen at most every 10 seconds. You can change it at
any time. [guide.md](../src/display/guide.md) lists the functions a script can
call, and [summary.py](../src/display/summary.py) is the built-in display as a
script.

## Errors

A file that isn't valid is refused with the place that is wrong:

```text
show.each_host.show.rows[1].graph.data: unknown variant `cpu.pct`, expected one of …
```

_Model: claude-opus-5-6 | Harness: Claude Code | Operator: Shawn Hartsock | Date: 2027-01-01_
