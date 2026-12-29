# 2. Our own small renderer for native apps

**Decided:** DMFL uses Taffy for layout, Parley for text and tiny-skia for drawing, instead of
Blitz with Stylo and Vello as the brief suggested.

- DMFL supports a fixed part of CSS and refuses the rest, so a complete CSS engine would
  mostly go unused, and would let through what DMFL doesn't promise.
- Each app has its own process. Without a graphics context they start sooner and use less
  memory, and a faulty app can't upset the graphics driver.
- Drawing on the processor also works in a virtual machine and in tests.

Moving, scrolling and fading are done by Porthole with finished layers, so an app isn't drawn
again for them. An element with `position: absolute` and a `z-index` above 0 gets its own
layer for this reason.

**Open:** large windows on 4K screens may need the graphics card. Only `paint.rs` in DMFL
would change.
