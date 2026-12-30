-- Example krax config. Copy to ~/.config/krax/init.lua and edit.
--
-- Settings are assigned, behaviour is registered, nothing is returned.
-- Anything you do not mention keeps krax's default; `krax config check`
-- loads this file and reports problems without starting anything.

local krax = require("krax")

-- krax.shell = "/bin/zsh"          -- default: $SHELL
krax.term = "xterm-256color"
krax.scrollback = 20000
krax.mouse = true
krax.images = true   -- kitty-graphics images (fex previews, kitten icat) in forn/kitty/ghostty

-- Pane separators, and floats' own borders (float and float_inactive fall
-- back to active and inactive). The session picker and the float rain
-- follow `float` unless krax.picker.border / krax.animations.colors say
-- otherwise.
krax.border = { active = "#7aa2f7", inactive = "#414868", float = "#bb9af7" }

-- Keys: a keyed map over the defaults (Alt chords, no prefix).
-- A value is an action, a function, or false to unbind a default.
krax.keys["alt+y"] = krax.action.float.toggle("fex")
krax.keys["alt+c"] = krax.action.float.toggle("claude")
krax.keys["alt+e"] = krax.action.float.toggle("lazygit")
krax.keys["alt+shift+c"] = krax.action.reload()

-- A function bound to a key gets krax.live, bound to the client that pressed it.
-- Wrapping a binding as { fn, desc = "…" } names it in the alt+? key menu.
krax.keys["alt+p"] = {
  function(ctx)
    local pane = ctx.pane()
    ctx.notify(("%s in %s"):format(pane.process or "?", pane.cwd or "?"))
  end,
  desc = "show the pane's program and folder",
}

-- Floats: named popups. Hiding one keeps its program running; toggling it
-- back shows it exactly as it was. One is up at a time: showing another hides
-- the one that was up. `per_cwd` keeps one instance per directory, `per_git` one per
-- repository. `env = { NAME = "value" }` sets variables for the program.
krax.floats.fex = { command = "fex", cwd = "pane", per_cwd = true, width = 90, height = 85 }
krax.floats.claude = { command = "claude", cwd = "pane", per_git = true, width = 90, height = 90, title = "claude" }
krax.floats.lazygit = { command = "lazygit", cwd = "pane", width = 95, height = 95 }
-- krax.floats.scratch = false     -- remove the default alt+f scratch shell

-- Floats come and go in Matrix rain (milliseconds; 0 = instant, or `false`
-- for none). `colors` gives each column one of them (default: the float
-- border's); `style` accepts any kine transition: "rain", "dissolve", "fade",
-- "suction", "crt", "origami", "ember" or "vortex". A float with
-- `animate = false` always appears and goes at once.
krax.animations = { show = 360, hide = 380, style = "rain" }

-- Drag to select text in a pane, as in forn: it is copied when you let go,
-- and a middle click pastes it. Double-click takes a word, triple-click a
-- line, alt+drag a block.
-- `take_drag` does that inside programs that use the mouse too (true for
-- all, or a list of names); they still get clicks and the wheel.
krax.selection = { copy_on_select = true, bg = "#33467c", take_drag = { "claude", "codex" } }

-- Ask before alt+x closes a pane.
-- krax.confirm_close = true

-- Status bar. Start from a preset ("default", "pills", "powerline", "minimal")
-- and override any zone (left / center / right), chrome (position, padding,
-- fill, border, separator, tab_separator), style, or formatter (tab_format,
-- session_format). Built-in widgets: "session", "tabs", "mode", "message",
-- "clock", "cwd", "pane", "float", "zoom".
-- krax.status.preset = "pills"
-- krax.status.border = { char = "─", fg = "#414868" }
-- krax.status.left   = { "session", "cwd" }
-- krax.status.center = { "tabs" }
-- krax.status.right  = { "message", "mode", "pane", "clock" }
krax.status.position = "bottom"
krax.status.style = { bg = "#1a1b26", fg = "#a9b1d6" }
krax.status.session = { bg = "#7aa2f7", fg = "#1a1b26", bold = true }
krax.status.active_tab = { bg = "#3b4261", fg = "#c0caf5", bold = true }

krax.status.right = function(ctx)
  local pane = ctx.pane()
  local cwd = (pane.cwd or ""):gsub("^" .. (os.getenv("HOME") or "~"), "~")
  return {
    { text = " " .. cwd .. " ", fg = "#565f89" },
    { text = os.date(" %H:%M "), fg = "#7aa2f7", bold = true },
  }
end

-- Events: register as many handlers as you like; one raising does not stop
-- the others.
krax.on.pane_exit(function(ev)
  if ev.code ~= 0 then
    krax.live.notify(("pane %d exited with %d"):format(ev.pane, ev.code))
  end
end)
