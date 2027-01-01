title = ("{host} {clock} {state} | CPU:{cpu.percent} | MEM:{memory.percent}"
         " | TX:{network.sent} RX:{network.received}")
large = box(title, color="blue", show=columns(
    box("CPU {cpu.percent} {cpu.celsius}", graph("cpu.percent"), color="cyan"),
    box("MEM {memory.percent} {memory.used}/{memory.total}", graph("memory.percent"), color="yellow"),
    box("NET TX:{network.sent} RX:{network.received}",
        mirror("network.sent", "network.received"), color="green"),
    when("gpu.percent", box("GPU {gpu.percent} {gpu.celsius}",
                            mirror("gpu.percent", "gpu.memory_percent"), color="magenta")),
    box("{processes.count} processes", processes(), color="gray"),
))
compact = rows(
    text("{host}  {clock}  {state}  CPU {cpu.percent}  MEM {memory.percent}  Disk {disk.percent}"),
    columns(
        fixed(18, meter("CPU", "cpu.percent")),
        fixed(18, meter("MEM", "memory.percent")),
        text("  TX {network.sent}  RX {network.received}  GPU {gpu.percent}"),
    ),
)
monty = columns(fixed(14, box("Monty", portrait(), color="green")), text(""))
dashboard("Summary", fit(
    choice(rows(each_host(6, large), fixed(6, monty)),
           min_width=96, min_height=36, min_height_per_host=8),
    choice(each_host(6, large), min_width=96, min_height_per_host=6),
    choice(each_host(2, compact), min_width=58, min_height_per_host=2),
    each_host(1, text("{host} {state} CPU {cpu.percent} MEM {memory.percent}")),
))
