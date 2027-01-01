# 13. Games on the server, drawn by the PC

**Considered, and not built.** The game would run on the server, with its logic, physics and files. Its drawing commands would go to the PC,
whose graphics card does all the drawing. No video is sent.

```
server: game → vkd3d/DXVK → our Vulkan driver → recorder ─┐  commands, changed memory
PC:     screen ← Porthole ← graphics card ← player ←──────┘  ← input, "frame done", small results
```

- **Our Vulkan driver** on the server pretends to be the card of the PC. It answers what it can itself (limits, sizes, handles) and writes the
  rest into a stream. Proton turns Direct3D into Vulkan anyway, so one driver is enough. Mesa's Venus does this between a virtual machine
  and its host, and its encoding could be reused.
- **Data goes once.** Textures, models and shaders are sent by hash in chunks, as programs are now, and the PC keeps them on its drive.
- **Memory that both write to** is the hard part. Venus can share it, and a network can't. Changed pages have to be found and sent
  before each submission.
- **Waiting** is the other one. A game that waits for a result of the card stops for a round trip, so the server has to answer early where
  it may, and run 1 or 2 frames ahead.

| | Needed | Here now |
| --- | --- | --- |
| Commands and changing data | a guess of 0.5 to 3 MB a frame for a large game, so 30 to 180 MB/s at 60 fps | 110 MB/s by cable, less by Wi-Fi |
| First load | 3 to 6.5 GB of graphics memory in Cyberpunk, unpacked | 1 minute by cable at best, then from the drive |
| Delay | input there, commands back | a round trip more: 1 ms by cable, 7 by this Wi-Fi with peaks of 150 |
| Processor | the whole game | a Ryzen 7 3700X, slower than most gaming PCs |
| Memory | 8 GB and more for Cyberpunk | 15 GB for everything |

**Feasible now** for old and small games, and programs with 3D, over a cable. **Not for Cyberpunk**: too much changes each frame, and the server
would make it slower, as the PC has the better processor. It also rules out most anti-cheat.

It makes sense for PCs with a weak processor or little memory and a good card, with a strong server and a 2.5 Gbit/s cable.

**First step, if wanted:** a Vulkan layer that only counts what a real game sends each frame, and how often it reads back. That takes the guess
out of the table, and says whether the rest is worth building.
