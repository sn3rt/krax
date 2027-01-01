-- Builds the `krax` module table before init.lua runs. The host passes the
-- table to fill and a few native functions; everything a config touches is
-- plain Lua data it can assign onto, read back, or loop over.
local krax, native = ...

-- Settings and keyed registrations start empty: anything a config does not
-- mention keeps krax's default. `krax.keys[chord] = false` removes a default.
krax.keys = {}
krax.floats = {}
krax.status = {}
krax.border = {}
krax.animations = {}
krax.selection = {}
krax.picker = {}

krax._callbacks = {}
krax._status_fns = {}

-- Events: list-form registration, as often as you like. One handler raising
-- is reported and the others still run.
local EVENTS = {
  "attach", "detach", "session_created", "session_closed",
  "pane_exit", "cwd", "title", "bell", "float_show", "float_hide",
}
krax._handlers = {}
local on = {}
for _, name in ipairs(EVENTS) do
  krax._handlers[name] = {}
  on[name] = function(fn)
    if type(fn) ~= "function" then
      error("krax.on." .. name .. " needs a function", 2)
    end
    table.insert(krax._handlers[name], fn)
  end
end
krax.on = setmetatable(on, {
  __index = function(_, k)
    error("krax.on: unknown event '" .. tostring(k) .. "' (known: " .. table.concat(EVENTS, ", ") .. ")", 2)
  end,
  __newindex = function(_, k)
    error("register with krax.on." .. tostring(k) .. "(fn), do not assign", 2)
  end,
})

-- Actions are plain tables, so they can be stored, compared and passed to
-- `krax.live.act`.
local function act(name, fields)
  local t = fields or {}
  t.__krax_action = name
  return t
end

krax.action = {
  focus = function(dir) return act("focus", { dir = dir }) end,
  resize = function(dir, amount) return act("resize", { dir = dir, amount = amount }) end,
  split = function(dir) return act("split", { dir = dir or "auto" }) end,
  close = function() return act("close") end,
  zoom = function() return act("zoom") end,
  equalize = function() return act("equalize") end,
  swap = function(dir) return act("swap", { dir = dir }) end,
  rotate = function() return act("rotate") end,
  detach = function() return act("detach") end,
  lock = function() return act("lock") end,
  scroll = function() return act("scroll") end,
  copy = function() return act("copy") end,
  reload = function() return act("reload") end,
  help = function() return act("help") end,
  send = function(text) return act("send", { text = text }) end,
  pane = {
    -- "prev", "next", "new" or a tab number
    to_tab = function(tab)
      return act("pane.to_tab", type(tab) == "number" and { index = tab } or { name = tab })
    end,
  },
  tab = {
    new = function() return act("tab.new") end,
    next = function() return act("tab.next") end,
    prev = function() return act("tab.prev") end,
    last = function() return act("tab.last") end,
    select = function(index) return act("tab.select", { index = index }) end,
    rename = function() return act("tab.rename") end,
    close = function() return act("tab.close") end,
  },
  float = {
    toggle = function(name) return act("float.toggle", { name = name }) end,
    show = function(name) return act("float.show", { name = name }) end,
    hide = function(name) return act("float.hide", { name = name }) end,
    hide_all = function() return act("float.hide_all") end,
  },
  session = {
    picker = function() return act("session.picker") end,
    next = function() return act("session.next") end,
    prev = function() return act("session.prev") end,
    new = function() return act("session.new") end,
    rename = function() return act("session.rename") end,
    cd = function() return act("session.cd") end,
  },
}

-- The live surface: the same functions the socket API dispatches into.
krax.live = {}
for _, verb in ipairs(native.verbs) do
  krax.live[verb] = function(...)
    return native.call(verb, ...)
  end
end
