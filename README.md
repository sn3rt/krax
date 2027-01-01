# krax

A terminal multiplexer driven by Alt chords: sessions you can detach from and
reattach to, tabs, splits, and floating popups you can show and hide while
the program inside keeps running (fex, claude, lazygit, a scratch shell).

One server per `-L` name owns every session, PTY and screen (parsed with
libghostty-vt). Clients are thin: they forward keys and draw what the server
sends. Configuration is Lua (`~/.config/krax/init.lua`).

## Build

```sh
direnv allow          # or: nix develop
cargo build --release
nix build             # ./result/bin/krax
```

## Use

```sh
krax                      # open this folder: attach to its session, or start one
krax ~/src/project        # the same for another folder (./ls for one named like a command)
krax new -s work -c ~/src # new session (-d: don't attach, -A: attach if it exists, -- cmd)
krax a [-t work]          # attach (most recent session by default)
krax ls                   # list sessions
krax kill -t work         # kill a session
krax rename work play
krax cd ~/src/other       # move this session to another folder (default: the current one)
krax kill-server
krax float -e NO_COLOR=1 -- make  # set variables for it
krax float --wait -- fzf  # ad-hoc float in the current session; exit code passes through
```

Inside a pane, `$KRAX` is set; `krax` refuses to nest unless given `-f`.

**Changing folder:** `krax cd` in a pane, or alt+shift+d from anywhere, gives the session a new folder. New tabs, splits and floats then start there, and `krax <folder>` finds the session by it. Programs already running stay where they are, and the session keeps its name. To have the shell you type `krax cd` in go there too, add this to `~/.zshrc` or `~/.bashrc` (a program can't move the shell that ran it):

```sh
command -v krax >/dev/null && eval "$(krax shell-init)"
```

Going somewhere else in a pane (`cd`) makes that pane's own folder count again for what you open from it. A float that is already running keeps its folder too, unless it is `per_cwd` or `per_git`: those open a new instance for the new one.

When a session ends (you `exit` its last shell, or `krax kill` it), you leave krax with it. You aren't moved into another session that happens to be running; that one keeps running in the background. Killing your own session from the picker is the exception: you're still picking, so you stay in the picker.

**Environment:** new panes, tabs and floats get the environment of the client that attached last (`PATH`, direnv and nix variables, `SSH_AUTH_SOCK`). Attach again from a fresh shell to refresh it. Programs already running keep the environment they started with. Switching a client to another session brings only its connection variables along (`SSH_*`, `DISPLAY`, `WAYLAND_DISPLAY` and the like), so each session keeps its own project's `PATH`.

## Keys

No prefix: Alt chords act directly, everything else goes to the focused pane.

| key | action | key | action |
|---|---|---|---|
| alt+h/j/k/l, alt+arrows | focus pane | alt+shift+h/j/k/l | resize |
| alt+n | new pane (splits the longer side) | alt+v / alt+s | split right / down |
| alt+x | close pane | alt+z | zoom |
| alt+= | equalize | alt+t | new tab |
| ctrl+alt+shift+h/j/k/l, or arrows | swap with that neighbour | alt+shift+t | turn splits: side by side ↔ stacked |
| ctrl+alt+h/l, or left/right | move pane to previous / next tab | ctrl+alt+n | move pane to a new tab |
| alt+1..9 | go to tab | alt+i / alt+o | previous / next tab |
| alt+tab | last tab | alt+r | rename tab |
| alt+f | toggle the scratch float | alt+shift+f | hide all floats |
| alt+w | sessions & tabs picker | alt+shift+r | rename session |
| alt+( / alt+) | previous / next session | alt+u | scroll / copy mode |
| alt+g | lock (only alt+g works until pressed again) | alt+d | detach |
| alt+shift+d | change the session's folder | alt+? | key menu: every binding in effect |

- **Moving panes:** a moved pane keeps its program and the focus. Moving the last pane out of a tab closes that tab. A terminal without the kitty keyboard protocol can't send every ctrl+alt+shift chord, so there you can bind others. For example, to swap on alt+shift, as in many tmux configs, in place of resize:

  ```lua
  for key, dir in pairs({ h = "left", j = "down", k = "up", l = "right" }) do
    krax.keys["alt+shift+" .. key] = krax.action.swap(dir)
  end
  ```

  The others are `krax.action.rotate()` and `krax.action.pane.to_tab("prev" | "next" | "new" | 3)`.
- **Key menu:** alt+? lists the keys krax actually uses: the defaults, with your config's changes applied (rebound keys show your binding, unbound ones are gone). `j`/`k` move, `enter` runs the highlighted key, `q` closes. Any Alt chord still does its job from inside it.
- **Picker:** `j`/`k` move, `enter` switches, `n` new, `r` rename, `x` kill, `q` closes.
- **Scroll mode** starts at the program's cursor and moves like vi:
  - `h`/`j`/`k`/`l`, `w`/`b`/`e`, `0`/`^`/`$`, `g`/`G` and `ctrl+d`/`u`/`f`/`b` move; `[`/`]` jump between prompts.
  - `/` searches down and `?` up, through the whole history; `n`/`N` go on to the next match or back. Matches light up as you type. A search in lower case ignores case. It looks for plain text, not a regular expression.
  - `v` (or space) marks characters and `V` marks whole lines. `y` or `enter` copies over OSC 52 and leaves; with nothing marked it copies the line. A line that only wrapped to fit the pane is copied as one.
  - `q` or `esc` leaves.
- **Mouse:** click focuses or picks a tab, and the wheel scrolls. Drag to select text and copy it, as in forn: see [Selecting text](#selecting-text). If the program asked for the mouse, events go to it.

## Config

`~/.config/krax/init.lua`. See [`config/init.lua`](config/init.lua) for a
fuller example. The file assigns settings, registers behaviour and returns
nothing. Anything it doesn't mention keeps its default.

```lua
local krax = require("krax")

krax.scrollback = 20000
krax.border = { active = "#7aa2f7", inactive = "#414868", float = "#bb9af7" }

krax.floats.fex = { command = "fex", cwd = "pane", per_cwd = true, width = 90, height = 85 }
krax.keys["alt+y"] = krax.action.float.toggle("fex")
krax.keys["alt+d"] = false                       -- unbind a default
krax.keys["alt+p"] = function(ctx) ctx.notify(ctx.pane().cwd) end
krax.keys["alt+o"] = { function(ctx) end, desc = "open project" }  -- named in the alt+? menu

krax.status.right = function(ctx) return os.date(" %H:%M ") end
krax.on.pane_exit(function(ev) end)              -- attach, detach, session_created, session_closed,
                                                 -- pane_exit, cwd, title, bell, float_show, float_hide
```

- **Floats:** set `command` (a string or an argv list), `cwd` (`"pane"`, `"session"` or a path), `width` and `height` in percent, optional `x` and `y`, plus `title`, `per_cwd` (one instance per directory), `per_git` (one per git working tree, started at its root, so every folder of a project shares it; worktrees and submodules get their own), `env` (variables for its program, such as `{ NO_COLOR = "1" }`, taken literally), `close_on_exit` and `animate`. Hiding a float keeps its program running. One float is up at a time: showing another hides the one that was up (the rain wipes it as it uncovers the new one). Ad-hoc floats from `krax float` open on top of it instead, so a picker a program opens keeps its parent in view.
- **Float animations:** floats come and go in Matrix rain, like 0xin's windows. See [Float animations](#float-animations).
- **Key descriptions:** the alt+? menu describes built-in actions itself. For your own, wrap the binding with a `desc`, as in neovim's keymaps: `{ fn, desc = "…" }` or `{ krax.action.float.toggle("fex"), desc = "files" }`. A function without one is listed by where it's defined (`function, init.lua:24`).
- **Closing:** `krax.confirm_close = true` makes the keys that close a pane, float or tab ask first (`y` closes, any other key doesn't). Closing from Lua or `krax api` never asks.
- **Errors:**
  - `krax config check [path]` loads a config and reports problems.
  - A raise while loading the config is fatal and names file and line.
  - A raise inside a handler is reported and survived.
  - `krax.action.reload()` reloads, and keeps the old config if the new one fails.
- **Plugins** follow neovim's runtimepath, in `~/.config/krax/`:
  - files under `plugin/*.lua` run;
  - modules under `lua/` are `require`d;
  - `pack/*/start/*` and `after/` work as in neovim.
  - `--no-plugins` turns them all off.

## Colours

Everything krax draws itself can take your theme's colours. A colour is
`"#rrggbb"`, a palette index `0`–`255` as a string, or a name such as
`"blue"`; a style is a table of `fg`, `bg`, `bold`, `italic`, `dim`,
`underline` and `reverse`.

```lua
krax.border = {
  active = "#7aa2f7",          -- separators around the focused pane
  inactive = "#414868",        -- the other separators, and the dots filling space a smaller client cannot use
  float = "#bb9af7",           -- a focused float's border and title (default: active)
  float_inactive = "#565f89",  -- a float that is up but not focused (default: inactive)
}
krax.status.style = { fg = "#a9b1d6", bg = "#1a1b26" }   -- also session, tab, active_tab, mode
krax.picker = {
  border = "#bb9af7",                                    -- default: border.float
  session = { fg = "#c0caf5", bold = true },
  tab = { fg = "#565f89" },
  selected = { fg = "#1a1b26", bg = "#bb9af7" },         -- default: the row inverted
  hint = { fg = "#414868" },
}
krax.selection = { bg = "#33467c" }                      -- mouse selections and scroll-mode marks
krax.animations = { colors = { "#bb9af7" } }             -- the rain (default: border.float)
```

Floats default to the pane colours, so a theme that sets only `active` and
`inactive` looks as before. Setting `float` makes floats and the session
picker stand apart from the panes. The alt+? key menu uses the picker's
colours, with its keys in the picker's border colour.

## Status bar

By default the status bar puts the session and clickable tabs on the left and
mode badges plus the clock on the right, on one row at the bottom. You can
reshape it to match your desktop bar (Waybar pills, Powerline, centered tabs,
bordered or rule-line minimal bar) using `krax.status`:

```lua
-- Pick a starting look ("default", "pills", "powerline", "minimal") and tweak
-- anything you like on top of it:
krax.status.preset = "pills"
krax.status.position = "top"                             -- "top" or "bottom"
krax.status.padding = 1                                  -- outer left/right margin (0..16)
krax.status.fill = " "                                   -- background fill char (e.g. "─" for a rule line)
krax.status.border = { char = "─", fg = "#414868" }      -- optional 1-row divider between panes and bar

-- Three composable zones: mix built-in widget names, static styled tables and
-- functions `function(ctx) ... end` (or `false` to leave a zone empty).
-- Built-in widgets: "session", "tabs", "mode", "message", "clock", "cwd",
-- "pane", "float", "zoom".
krax.status.left   = { "session", "cwd" }
krax.status.center = { "tabs" }
krax.status.right  = { "message", "mode", "pane", "clock" }

-- Custom tab / session formatters keep mouse-click tab switching working:
krax.status.tab_separator = " "
krax.status.tab_format = function(tab, ctx)
  local bg = tab.active and "#7aa2f7" or "#292e42"
  local fg = tab.active and "#1a1b26" or "#a9b1d6"
  return {
    { text = "", fg = bg },
    { text = string.format(" %d:%s%s ", tab.index, tab.name, tab.zoomed and " [Z]" or ""), fg = fg, bg = bg, bold = tab.active },
    { text = "", fg = bg },
  }
end
```

- Any segment returned from `left`, `center` or `right` can also pass
  `tab = 1` (1-based index) to make custom tab bars clickable.
- `krax.status.separator` sets the separator between widgets in a zone, and
  `krax.status.fill_style` styles the fill character separately from text.
- Existing configs that only assign `krax.status.left = fn` or
  `krax.status.right = fn` continue to work unchanged.

## Selecting text

Selecting works the way it does in forn, but inside each pane:

- **Drag** to select. The selection stays in its pane, even if you drag past
  the pane's edge. **Alt+drag** selects a block of columns.
- **Double-click** selects a word and **triple-click** a line.
- **Let go** and it is copied to the clipboard of the terminal you attach
  from (OSC 52) and the status bar says `copied`.
- **Middle-click** pastes the last text you copied in krax.
- **Typing** clears the selection.

A program that asked for the mouse (fex, an editor, claude) gets the mouse
instead. **Shift+drag** leaves krax out entirely: forn or kitty select
across the whole window, as they would without krax. Or let krax have the
drags with `take_drag`, for some programs (by process name, as shown in the
tab) or all: dragging then selects and copies as anywhere else, while clicks
and the wheel still reach the program. In an editor you probably want the
drags left alone.

```lua
krax.selection = { copy_on_select = true, bg = "#33467c" }  -- forn's defaults; fg unset keeps the text's colour
krax.selection = { take_drag = { "claude", "codex" } }        -- drags select text in these programs (true: in all)
krax.keys["alt+shift+y"] = krax.action.copy()                -- copy by key, e.g. with copy_on_select = false
```

## Links

Hyperlinks a program prints (OSC 8: `ls --hyperlink`, `gcc`, claude) keep
working in panes, and stay with their text through scrolling and reattaching.
Your terminal opens them. As krax uses the mouse, that takes the keys your
terminal wants when a program has it, such as ctrl+shift+click in kitty.

## Float animations

Floats come and go in Matrix rain, the same as 0xin's windows. Each column
has a head that falls from the top, a little sooner or later and faster or
slower than its neighbours, with a fading, gappy trail of flickering glyphs
behind it. Opening, the rain uncovers the float from the top down and tints
it as it passes. Hiding or closing, it wipes the float away from the top
down, over whatever is beneath. Every run falls a little differently.

The motion itself comes from [kine](https://github.com/sn3rt/kine), the
animation library the family shares: the timing, the rain's columns and the
dissolve's pieces are the same ones 0xin draws over its windows and buff
uses to clear a screen. krax only paints them into terminal cells.

```lua
krax.animations = { show = 360, hide = 380 }             -- milliseconds; 0 makes that direction instant
krax.animations = { colors = { "#00ff66", "#7aa2f7" } }  -- one per column (default: border.float)
krax.animations = { style = "dissolve" }                 -- buff's clear instead: pieces lift off and fade
krax.animations = false                                  -- every float appears and goes at once
krax.floats.picker = { command = "fzf", animate = false } -- just this one
```

- The change takes effect at once: focus, keys and `krax api floats` see a
  hidden float as hidden while the rain is still falling on screen.
- Toggling again mid-way turns round within the same run.
- `krax float --no-animate -- cmd` opens an ad-hoc float without it.
- The rain fades toward the colours of the terminal you attach from: krax
  asks it with OSC 10/11/4 when attaching. Programs in panes get the same
  colours when they ask (buff, fex, editors).
- Images in a float are uncovered and wiped with it, cell by cell.
- `style` takes any of kine's 8 open/close transition styles: `rain`,
  `dissolve`, `fade`, `suction`, `crt`, `origami`, `ember` or `vortex`.
  Pulse-only styles (`shockwave`) warn and keep the current style.

## Images

Programs that use the kitty graphics protocol show images in panes. That
covers fex and other ratatui-image programs, `kitten icat`, and image viewers.
Your terminal has to support kitty graphics with unicode placeholders, as
forn, kitty and ghostty do.

- krax keeps each pane's images. It re-sends the visible ones to every
  attached terminal and draws them as placeholder cells.
- Because they are cells, images clip to their pane, hide under floats,
  scroll with the text and survive detaching and reattaching.
- Programs are told the real cell size of your terminal, through `CSI 16 t`
  and the pty's pixel size, so they size images correctly.
- On a terminal without kitty graphics the image cells stay blank.
- `krax.images = false` refuses images entirely, so programs fall back to
  text previews.
- `krax api images` lists a pane's placements and where they are drawn.

## buff

[buff](../buff) works inside krax through its `hooks/krax.lua` hook, which
reads the pane's own screen. Load it before the forn hook, so a pane inside
krax inside forn clears the pane rather than the whole window.

## Security

- **History** stays in the server's memory: it is never written to disk, is
  kept out of crash dumps, and is gone when the pane closes.
- **Other users** can't connect. The socket directory is yours alone, and krax
  refuses one that belongs to, or can be written to by, somebody else.
- **Programs running as you** can do what you can: read the visible screens
  and type into panes, as with tmux. That includes the ones in your panes.
- **Names and pasted text** lose their control characters, so they can't
  smuggle escape sequences into your terminal or end a paste early.
- **Programs in panes** can set your clipboard (OSC 52) but not read it.

## Talking to krax from other programs

The socket is `$XDG_RUNTIME_DIR/krax/<name>.sock`, or `$KRAX_SOCKET` inside a pane.

- **Framing:** each message is a 4-byte big-endian length followed by a JSON body.
- **Requests and replies:** a request is `{"call": "panes", "args": [...]}`. The reply is `{"ok": true, "n": 1, "result": [...]}` or `{"ok": false, "error": "..."}`.
- **Connections** stay open between calls.

```sh
krax api sessions
krax api screen_text '{"format":"vt"}'
krax lua-api > krax.lua   # plain-Lua client for other tools (connect / fetch / verbs)
```

- **Exposed verbs:** `sessions session tabs panes pane floats screen_text images cwd focus float_show float_hide float_toggle select_tab rename chdir notify act verbs client`. They are the same functions the config uses as `krax.live`.
- **CLI-only verbs** (`new_session kill_session float_open send kill_server`) give the same power as a shell running as your user. Only same-uid peers are accepted.
