# What's new

The highlights of each line of releases; every release, with what changed, is in [Releases](https://github.com/k4ditano/pleamar/releases).

- **Language 0.18: where a property is heading, `target(prop)`.** In a rule `x` is where the
  property is now, halfway while it moves, so a wheel notch during a long move brought its goal
  closer and it braked. `on scroll strip { x: clamp(target(x) - wheel * 100, 0, 1000) }` adds
  each notch to where it was going. Reference, 13.

- **Big scenes read faster.** A scene that mounts many units with a model (twenty tables in a
  chat) is compiled several times faster: each mount looked for its model's fields among all the
  facts of the scene. And `PLEAMAR_MEMORY=1` says what the card holds, beside the heap.

- **The pen: `pointer.pressure`, `pointer.kind`, `mouse.trail`.** A scene reads how hard the
  pointer presses (0 to 1; 1 for a mouse button) and what it is (0 mouse, 1 finger, 2 pen) like
  `pointer.x`, and the Luau logic as `mouse.pressure` and `mouse.kind`. `mouse.trail` hands the
  logic every place (x, y, pressure) the pointer went through while pressed since it last read it,
  the browser's coalesced events included, so a fast Apple Pencil stroke has all its points. The
  language version stays 0.17. Reference, 8.

- **Language 0.17: a pixel look everywhere, `steps:` and `caret: block`.** `steps: 2` on
  anything with `corner:` —a box, a row or column's fill, border and clip, a shader— draws its
  rounded corners as a pixel staircase of 2 of its own units a step: crisp, every pixel in or
  out, the outline following the steps, scaled and turned with the shape, and live, so one
  theme value switches an app between smooth and stepped (`steps: 0` is the smooth corner of
  always). And an input's `caret: block` (with an optional colour, `caret: block, #5fd0d8`) is
  a solid block one letter wide that blinks on and off. With `pixel:` groups and `pixels`
  pictures, a whole interface can look like pixel art: Recipes, *A pixel look*. Reference, 8.2.
  And `image note = html from body transparent`: a document painted without its white paper,
  so what is behind it (the card, the theme, a picture) shows through. Reference, 8.

- **Language 0.16: pixel art that moves smoothly, `pixel:`.** A group with `pixel: 2, outline
  #1c1a1d, levels 6` is drawn as pixel art in its own coordinates —each texel filled or empty,
  with the colour that covers most of it, an optional outline and fewer colours— and that
  picture is moved, turned and scaled whole with the group: parts of an avatar bob and turn as
  rigid blocks of pixels a fraction of a pixel at a time, instead of crawling as a pixelating
  shader does. Painted again only when what the group holds changes; the same insides in many
  rows share one picture. And a picture the logic draws pixel by pixel (`image … = canvas`),
  also a library's or a unit's own logic (a piece's), on canvases that are its own and saved only
  in its own folder. Reference, 8.2.

- **A document inside a scene: `image mail = html from body`.** An HTML document —a received
  e-mail with its tables and pictures, a page of help, a rich notification— drawn by the scene as
  a page of the web would draw it, with no JavaScript, no forms, and **nothing from the network**
  (only `data:` and local files are served: a tracking pixel is never fetched). It is laid out and
  painted on a thread of its own with Blitz, cached by (text, width, scale), and drawn at the card's
  own pixels, in strips so a long one fits the textures; the scene reads its height with
  `measure: m` (`m.height`, 0 until ready; `m.cut` if it was taller than what is painted) and a
  press on its links reaches it as a markdown text's does (`on("link", …)`). A cargo feature,
  `html`, on by default; without it the element draws nothing. Reference, 8; `examples/html-mail.plm`.

- **0.9 (experimental): pleamar makes, measures and paints only what shows.**
  - *Rows.* The rows of a long `for` in a list that scrolls are instances of one
    row compiled once, and only those near the view are made. What a row hides
    (`show:`, an `if`) is not made until it shows. Rows gone far are kept a
    while, so going back does not make them again (`PLEAMAR_LAZY_ROWS_SECS`).
  - *Moving.* What only moves, a list that scrolls or a piece that slides, is
    placed again instead of put together again, and only what the damage touches
    is drawn. The frost behind a glass is kept while nothing under it changed.
  - *Resting.* The clock of a scene wakes it when something made from it
    changes, not at every frame. What nobody sees (a wave, a blink, a bind in a
    closed panel) sleeps.
  - *Pieces compiled alone.* `mount "piece.plm" Piece(…) while open as p` puts in
    a library's component that was compiled by itself and kept by its content: a
    save of that file compiles only that file. `share` gives the pieces the
    names of the host's colours and sizes. Reference, 5.2.
  - To tell where a difference comes from: `PLEAMAR_LAZY_ROWS=0` makes every row,
    and `PLEAMAR_CHECK_DIRTY=1`, `PLEAMAR_CHECK_SHORTCUTS=1` and
    `PLEAMAR_LAZY_CHECK=1` compare each shortcut with the whole work.

- **A reload gives its memory back.** Every scene is now read, worked out and
  let go on one thread, each in a heap of its own: a save, a list that grows or
  a page that opens no longer leaves the window holding what the scene before it
  took. On ola's desktop scene (~1 million instructions) the window stayed
  ~430 MB above its resting size after three saves; now it is within ~8 % of it.
  A scene too big to be worth keeping for a save undone (`PLEAMAR_SCENES_KEPT_MB`,
  300 MB together) is not kept. `PLEAMAR_SCENES_THREAD=off` and
  `PLEAMAR_SCENE_HEAPS=off` go back to how it was.

- **What a scene no longer needs is let go.** A big list that grew (a chat of
  160 messages) and has stayed under a third of its rows for a minute is read
  again with what it needs, by the same road it grew: nothing on screen
  changes, and on a big desktop scene it gives back most of what the long chat
  made (ola's: 2.7 → 0.96 million instructions). A page included with
  `while` is made only while it is open, plus its `keep`: when it opens the scene
  is read again with it (from the disk cache, where pages are read ahead while
  nobody is doing anything) and it appears when that reading comes, a fraction
  of a second to a second and a half on big scenes; closed, it is let go after
  its `keep`. `PLEAMAR_LET_GO=off` keeps everything made, as before (`rows` or
  `pages` lets go of only one of the two).

- **A big scene compiled once is read back from the disk.** A compiled scene is
  kept in `~/.cache/pleamar/scenes` (`PLEAMAR_SCENE_CACHE`: another folder, or
  `off`), keyed by this program, the scene's path, its rows and the variables the
  compiler reads, and used only while every file its compilation read says the
  same: the window's start, a reload, a theme put back, `--check` and the films
  read ola's desktop scene in ~0.3 s instead of compiling it in ~2 s. Up to six
  versions of each scene (two themes at the same paths), 1 GB at most
  (`PLEAMAR_SCENE_CACHE_MB`).

- **A chat follows a reply as it streams without moving all the time.** A list
  with `stick: end` that is at its end follows a new line or two in one frame,
  instead of a spring of ~35 frames for every line; a new message or a picture
  still travels. While a reply streams, a third fewer rounds and half the CPU.
  A big list in a window the layout works out (`view:`, a `for` with no `key`)
  makes only the rows its list has reached, as other big lists do, so a high
  `max` costs nothing until it is used. And a film (`--film`) ends when nobody
  reads what it says any more, or when it makes no frame for 30 s
  (`PLEAMAR_FILM_PATIENCE`), with 1.

- **The wheel goes to one list: the one the pointer is on.** Of lists with
  `view:` inside each other, the innermost that can still move takes the
  wheel, for each axis on its own; the outer one takes it only once the inner
  is at its end and the wheel has paused (300 ms), so a list inside a card
  scrolls without dragging the page under it. Of lists side by side in depth,
  the one drawn on top takes it: a list under a panel that covers it no longer
  scrolls instead of the one on the panel. A scene's own `on scroll` rules
  fire as they always did.

- **A scene swapped back is not compiled again, and the logic hears when the new
  one is on screen.** A reload whose files say what they said in a scene read
  before in this run —a theme swapped and swapped back, a save undone— gives
  that scene back as it was instead of compiling it (seconds for a big scene,
  milliseconds now): the render keeps the last scenes it let go
  (`PLEAMAR_SCENES_KEPT`, 2), each with what its reading took from the disk.
  A reading the files changed under is not sent but read again, and a logic
  changed with its scene waits for it however long it takes to compile. And
  **`on("shown", …)`** is heard when the scene is on screen —put in place and
  a frame painted with its texts and pictures laid out—: at start, and after
  each reload, also by a logic started again with it. The log says how long:
  `reload · the new scene on screen: … ms after its files changed`.

- **Pleamar's own pilot light, and what it will not record.** While a scene
  captures —a camera, a monitor, a microphone—, pleamar draws a small pill in
  the top right corner of each of its surfaces, after everything the scene
  draws: a red dot for a camera or a monitor, an orange one for a microphone.
  The scene cannot cover it, hide it, restyle it or fade it (an `opacity: 0`
  on everything leaves it there), it takes no input, and a scene that captures
  nothing is drawn exactly as before. `camera`, `screen` and `microphone` are
  marked ⚠ wherever what a scene or plugin asks for is shown —the line printed
  at start, `--approve`, and `--approve --json`, which also says `"sensitive":
  true` and which in `"captures"`—. And on purpose, **what the speakers play is
  never recorded**: an output's monitor (`….monitor` on Linux, WASAPI loopback
  on Windows) is not listed as an input, and `microphone.open` refuses it with
  an error that says so. Sharing the screen through the GNOME and KDE portal is
  not there yet.
- **A camera and a monitor, live.** `stream.open("cam", { camera = true })`
  and `stream.open("desk", { screen = "DP-1" })` make a live picture of the
  first camera or of a monitor, painted as any other: the newest frame only,
  decoded only while drawn. Linux speaks Video4Linux2 directly (MJPEG, NV12,
  I420, YUYV, made colour on the card) and copies a monitor with
  ext-image-copy-capture or wlr-screencopy only when it changes; Windows uses
  Media Foundation for the camera and DXGI Desktop Duplication for the screen.
  No new library on Linux; on Windows, the system's own. Each is a service the
  scene declares (`services: "camera"`, `"screen"`), shown with its permissions
  and by `--approve`; while one captures, the scene reads `camera.on` or
  `screen.on` for its pilot light, and pleamar logs when it starts and stops.
  `sys.ask("camera.devices")` and `sys.ask("screen.outputs")` list them.
- **The microphone, and sound on Windows.** With `services: "microphone"` a
  logic opens an input (`microphone.open({ device, rate, channels })`) and sends
  what it hears to a WAV in the scene's folder (`microphone.record`), to the
  input of a program it started —a speech-to-text reading 16-bit PCM—
  (`microphone.pipe(id)`), and into a level; it is told how it goes with
  `on("microphone", …)`, never sample by sample. While anything listens, the
  scene's `service microphone` says `microphone.on` for an indicator, and each
  start and stop is logged. Linux: a record stream of the sound server; Windows:
  WASAPI. And on Windows `sound.play` and `sound.tone` are heard now: the mixer
  goes out through WASAPI there. The mixer also takes a sound that arrives as it
  plays and counts what has sounded (the clock a video will keep to).
- **Language 0.15: a live picture declared, and the hosts it may come from.**
  `image cam = stream "cam", 0, 0` declares a live source, and the scene reads
  `stream.cam.width`, `.height`, `.fps`, `.live`, `.ended`, `.error` without the
  logic. `permissions { services: "stream"; hosts: "cam.local:8080" }` lets a
  source come from another machine; undeclared, only this one.
- **Live pictures: `stream:NAME`.** A picture whose frames come from another
  program —a browser's screencast, a camera through `ffmpeg`, a video a helper
  decodes— painted as they come, at 15–60 a second, without passing through
  the logic or the workshop that lays out the text: a thread per source keeps
  only the newest frame (never a queue), decodes it only while it is drawn,
  and the render puts it in a texture of its own and repaints only its box.
  `stream.open(name, { connect = "127.0.0.1:port" | spawn = {…} | file = … })`,
  and the scene draws `image v = from t, 0, 0` with the text `stream:NAME`.
  The feed is MJPEG, or a framed one with JPEG, PNG, RGBA, BGRA, I420 and NV12
  (YUV made colour on the card); pleamar answers `seen N` so a feeder can go at
  the pace of whoever looks. Linux and Windows alike, no new libraries.
- **perf: a scene left alone can go slower, and a strip moves at its own pace.**
  `input.idle` is the seconds since the person last touched the scene, read as
  a fact and never a reason for a round: `rate: 165, 30 while input.idle > 2`
  paints at the monitor's pace while it is used and at 30 while nobody touches
  it, and the first touch brings the full pace back in that very frame. And a
  `time` that the drawing reads only through `floor(time * k)` —a sticker's
  `cell: floor(time * 12)`— wakes the scene only when that changes: 12 rounds a
  second for it, not one per refresh.
- **Language 0.13 (exp2): a window drawn bigger, letters and all.**
  `surface { …; zoom: ui_zoom }` draws everything on a surface that many times
  bigger —layout, letters laid out again sharp at their size, pictures, where
  the pointer is and what it reaches—, read while it runs: change the fact and
  it lays out again in the same round, without loading the scene again. To the
  scene it measures that many times fewer pixels (`screen.width` is the window
  divided by the zoom), so a responsive layout simply gets less room, and a
  window's `min_size:` stays in the scene's pixels. Ctrl + and Ctrl − for an
  app's interface are three `on key` rules (a digit is a key now: `Ctrl+0`) and
  a fact. Below 100 % the letters are made at that size too: shrunk from 100 %,
  a thin stem —the «I» of «Italiano»— came and went with where the word was.
- **0.8.0-exp (exp2): a sheet of frames is made cell by cell.** Inline
  pictures, and `cell:` with its grid in numbers: each frame a whole number of
  real pixels, read only inside itself, so at 125 % a face from a strip no
  longer jumps up and down or shows a sliver of the next frame.
  `PLEAMAR_FILM_SCALE=1.25` films a scene as a monitor at that scale paints it.
- **0.8.0-exp (exp2): pictures among the words.** `![alt](where){…}` in a text
  —markdown or plain— is a picture the size of a letter on the line: it wraps
  with the word it touches, sits in bold and in links without becoming them,
  is selected with the words and copied as its alt. From a still, or from a
  sheet or strip of frames that plays by the clock (`{rows=48 fps=12}`), as
  `cell:` plays one, stopping with reduced motion and when it is not seen:
  an agent's face before its name in a conversation, a custom emoji. The
  language is still 0.12: what is new is what a text's words can say.
- **Language 0.12 (exp2): a window with a frame of its own does what a
  compositor's frame does.** `minimize self`, `maximize self`, `restore self`,
  `toggle maximize self` and `toggle fullscreen self` ask the compositor for the
  scene's own window; `self.maximized`, `self.fullscreen` and `self.active` say
  what it did, and `self.can_minimize`… what it can do; `on double bar` hears a
  double press, so a title bar maximizes on it. A compositor scene tells a program
  it has maximized it with `maximized:` on its `window`. Scenes from before read the same.
  Also: a part brought with `include` finds `lib:` and `import scene` as the
  scene does, and `--say … "fact x 1" "emit go"` reaches the logic in that order.
- **Language 0.11 (exp2): installed libraries.** `import "lib:tide/tokens"
  version "1.2"` brings a library installed once for several programs, looked
  for with `--lib`, `PLEAMAR_LIB_PATH`, a `lib/` next to the scene and
  `~/.local/share/pleamar/lib`; each library says its name, version and language
  in a `pleamar-lib` manifest, `--check` says which copy was used, and
  `pleamar lib vendor` copies them next to a program that carries its interface.
- **0.8 (experimental, on the `exp2` branch)**: several scenes in one process
  that talk to each other, checked at both ends (`import scene`, `uses scene`,
  events that say what they carry); text as people and agents write it
  (markdown with tables, links, pictures and code blocks, fields of several
  lines with undo, an input method, mentions and paste); lists with identity
  and windows that draw their own frame, popups out of popups, `pleamar:ui`'s
  menus and tables; colours with their transparency; a real blur and a finer
  glass; it runs on more graphics cards and says why when one cannot; and
  `--film` to see a scene without a screen. Try it with
  `git clone -b exp2 https://github.com/k4ditano/pleamar`.
- **0.6 — what the language would not let you write**: a quote inside a text
  (`\"`), a block that opens on the line after its header, and a colour chosen
  with `pick` or `if` inside a `let`.
- **0.5 — a round costs what changed**: a big scene only works out again what
  changed in it (a pleamar-wm round went from 1.2 ms to 0.4 ms), edges are
  sharper and blended as light would blend them, layouts can hold a chat
  (`stick: end`, `place:`, `tight:`), `motion.reduced` and `color.scheme` come
  from the desktop, and a scene paints on the same card the compositor paints with.
- **0.5.1 – 0.5.3**: the mouse's side buttons reach a scene, and apps and icons
  installed while a shell runs show up without restarting it.

Every release, with what changed: [Releases].


[Releases]: https://github.com/k4ditano/pleamar/releases
