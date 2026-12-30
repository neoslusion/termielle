//! Hyprland's Lua config (`hyprland.lua`, used by current Caelestia dotfiles).
//!
//! The config is a Lua program (variables, `require`, loops, helpers), so it
//! is run in an embedded Lua with a stand-in `hl` table that only records the
//! settings, binds, window rules and start-up commands. The recording is then
//! written out as the equivalent `hyprland.conf` lines, which the existing
//! `.conf` importer maps, so both formats share one mapping.
//!
//! Running it never changes anything outside: files the config writes stay
//! in memory, and commands are not run.

use std::fmt::Write as _;
use std::path::Path;

use mlua::{HookTriggers, Lua, Table, Value, VmState};

/// Lua instructions a config may run before it is stopped (a runaway loop).
const INSTRUCTION_BUDGET: u64 = 200_000_000;
const MEMORY_LIMIT: usize = 64 << 20;

/// Stand-ins for Hyprland's API and a sandbox for file writes and commands.
const PRELUDE: &str = r#"
local rec = { configs = {}, anims = {}, binds = {}, rules = {}, execs = {} }
__termielle = rec

-- Files the config writes are kept here, never on disk.
local overlay = {}
local real_open = io.open
local is_dir = __is_dir
__is_dir = nil
local function norm(p) return (tostring(p):gsub("\\", "/")) end

local function memory_reader(data)
    local pos = 1
    local f = {}
    function f:read(fmt)
        if pos > #data then return nil end
        fmt = fmt or "l"
        if fmt == "a" or fmt == "*a" then
            local out = data:sub(pos); pos = #data + 1; return out
        end
        local nl = data:find("\n", pos, true) or (#data + 1)
        local out = data:sub(pos, nl - 1); pos = nl + 1; return out
    end
    function f:lines() return function() return f:read("l") end end
    function f:close() return true end
    return f
end

io.open = function(path, mode)
    mode = mode or "r"
    local key = norm(path)
    if mode:find("[wa+]") then
        local buf = {}
        local f = {}
        function f:write(...)
            for _, s in ipairs({ ... }) do buf[#buf + 1] = tostring(s) end
            return f
        end
        function f:close() overlay[key] = table.concat(buf); return true end
        function f:flush() return f end
        return f
    end
    if overlay[key] then return memory_reader(overlay[key]) end
    -- Lua's usual test for a folder, which Windows itself always refuses.
    if key:sub(-2) == "/." and is_dir(key) then return memory_reader("") end
    return real_open(path, mode)
end
io.popen, os.execute, os.remove, os.rename, os.exit, os.tmpname = nil, nil, nil, nil, nil, nil

-- `require` also finds modules the config wrote to the overlay.
table.insert(package.searchers, 2, function(name)
    local rel = name:gsub("%.", "/")
    for template in package.path:gmatch("[^;]+") do
        local path = norm((template:gsub("%?", rel)))
        if overlay[path] then
            return assert(load(overlay[path], "@" .. path)), path
        end
    end
end)

-- Dispatchers become plain descriptions: hl.dsp.window.move({...}).
local function dispatcher(path)
    return setmetatable({}, {
        __index = function(_, k) return dispatcher(path == "" and k or path .. "." .. k) end,
        __call = function(_, args) return { __dsp = path, args = args } end,
    })
end

-- A bind given as a function is run once to see which dispatcher it uses.
local probing, probed = false, nil

local api = {
    dsp = dispatcher(""),
    config = function(t) if type(t) == "table" then rec.configs[#rec.configs + 1] = t end end,
    bind = function(key, action, flags)
        if type(action) == "function" then
            probing, probed = true, nil
            pcall(action)
            probing = false
            action = probed
        end
        if type(key) == "string" and type(action) == "table" and action.__dsp then
            local rep = type(flags) == "table" and flags.repeating == true
            rec.binds[#rec.binds + 1] = { key = key, dsp = action.__dsp, args = action.args, rep = rep }
        end
    end,
    dispatch = function(d) if probing and probed == nil then probed = d end end,
    -- The handle lets a config switch its rule off (`rule:set_enabled(false)`).
    window_rule = function(r)
        if type(r) ~= "table" then return nil end
        rec.rules[#rec.rules + 1] = r
        local methods = { set_enabled = function(_, on) r.__disabled = not on end }
        return setmetatable({}, { __index = function(_, k) return methods[k] or function() end end })
    end,
    exec_cmd = function(cmd) if type(cmd) == "string" then rec.execs[#rec.execs + 1] = cmd end end,
    on = function(event, f)
        if event == "hyprland.start" and type(f) == "function" then pcall(f) end
    end,
    -- Written as conf lines; springs have their own names, apart from beziers.
    curve = function(name, t)
        if type(t) ~= "table" then return end
        local line
        if t.type == "spring" then
            line = ("spring = spring:%s, %s, %s, %s"):format(name, t.mass, t.stiffness, t.damping)
        elseif type(t.points) == "table" then
            local a, b = t.points[1] or {}, t.points[2] or {}
            line = ("bezier = %s, %s, %s, %s, %s"):format(name, a[1], a[2], b[1], b[2])
        end
        rec.anims[#rec.anims + 1] = line
    end,
    animation = function(t)
        if type(t) ~= "table" then return end
        local curve = t.bezier or (t.spring and "spring:" .. t.spring) or "default"
        rec.anims[#rec.anims + 1] = ("animation = %s, %s, %s, %s, %s"):format(
            t.leaf, t.enabled == false and 0 or 1, t.speed, curve, t.style or "")
    end,
    -- Queries answer as a fresh session on workspace 1.
    get_active_workspace = function() return { id = 1, name = "1" } end,
    get_workspaces = function() return {} end,
    get_windows = function() return {} end,
    get_monitors = function() return {} end,
}
-- Anything else (env, monitor, gesture, layer rules...)
-- is accepted and ignored.
-- Unknown queries (`get_*`) answer nothing. Other calls return a handle
-- whose methods (`set_enabled`, ...) do nothing, as configs keep and call
-- the rules and layer rules they make.
local inert = setmetatable({}, { __index = function() return function() end end })
hl = setmetatable(api, { __index = function(_, k)
    if type(k) == "string" and k:match("^get_") then return function() return nil end end
    return function() return inert end
end })
"#;

/// Runs `hyprland.lua` at `path` and returns the equivalent `hyprland.conf`
/// text, plus notes on what could not be carried over.
pub fn lua_config_to_conf(path: &Path) -> Result<(String, Vec<String>), String> {
    let source = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let lua = Lua::new();
    lua.set_memory_limit(MEMORY_LIMIT)
        .map_err(|e| e.to_string())?;
    let budget = std::cell::Cell::new(0u64);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(100_000),
        move |_, _| {
            budget.set(budget.get() + 100_000);
            if budget.get() > INSTRUCTION_BUDGET {
                return Err(mlua::Error::runtime("config ran too long"));
            }
            Ok(VmState::Continue)
        },
    )
    .map_err(|e| e.to_string())?;
    setup(&lua, dir).map_err(|e| e.to_string())?;
    lua.load(PRELUDE)
        .set_name("termielle prelude")
        .exec()
        .map_err(|e| e.to_string())?;

    let mut notes = Vec::new();
    if let Err(err) = lua
        .load(&source)
        .set_name(format!("@{}", path.display()))
        .exec()
    {
        // What ran before the error is still used.
        notes.push(format!("{}: {err}", crate::dotfiles::LUA_STOPPED));
    }
    let rec: Table = lua
        .globals()
        .get("__termielle")
        .map_err(|e| e.to_string())?;
    let conf = to_conf(&rec, &mut notes).map_err(|e| e.to_string())?;
    Ok((conf, notes))
}

/// `require` searches the config's folder. `HOME` is the folder holding
/// `.config/hypr` when the config lives there (configs build their paths
/// from it), else the Windows profile.
fn setup(lua: &Lua, dir: &Path) -> mlua::Result<()> {
    let globals = lua.globals();
    // Configs find their own folder with `debug.getinfo(1, "S").source`;
    // only that read-only lookup of the debug library is offered.
    let getinfo = lua.create_function(|lua, (level, _what): (usize, Option<String>)| {
        let source = lua.inspect_stack(level, |d| {
            let s = d.source();
            (
                s.source.map(|c| c.into_owned()),
                s.short_src.map(|c| c.into_owned()),
            )
        });
        let Some((source, short_src)) = source else {
            return Ok(None);
        };
        let info = lua.create_table()?;
        info.set("source", source)?;
        info.set("short_src", short_src)?;
        Ok(Some(info))
    })?;
    let debug = lua.create_table()?;
    debug.set("getinfo", getinfo)?;
    debug.set(
        "traceback",
        lua.create_function(|_, msg: Option<String>| Ok(msg.unwrap_or_default()))?,
    )?;
    globals.set("debug", debug)?;
    globals.set(
        "__is_dir",
        lua.create_function(|_, path: String| Ok(Path::new(&path).is_dir()))?,
    )?;
    let package: Table = globals.get("package")?;
    let dir = dir.to_string_lossy().replace('\\', "/");
    package.set("path", format!("{dir}/?.lua;{dir}/?/init.lua"))?;
    let os: Table = globals.get("os")?;
    let config_home = dir
        .len()
        .checked_sub("/.config/hypr".len())
        .filter(|&i| dir.is_char_boundary(i) && dir[i..].eq_ignore_ascii_case("/.config/hypr"))
        .map(|i| dir[..i].to_owned());
    let getenv = lua.create_function(move |_, name: String| {
        let profile = || {
            std::env::var("USERPROFILE")
                .ok()
                .map(|h| h.replace('\\', "/"))
        };
        let home = || config_home.clone().or_else(profile);
        Ok(match name.as_str() {
            "HOME" => home(),
            "XDG_CONFIG_HOME" => std::env::var(&name)
                .ok()
                .or_else(|| home().map(|h| format!("{h}/.config"))),
            _ => std::env::var(&name).ok(),
        })
    })?;
    os.set("getenv", getenv)
}

fn to_conf(rec: &Table, notes: &mut Vec<String>) -> mlua::Result<String> {
    let mut out = String::new();
    let configs: Table = rec.get("configs")?;
    for cfg in configs.sequence_values::<Table>() {
        write_block(&mut out, &cfg?, 0)?;
    }
    let anims: Table = rec.get("anims")?;
    out.push_str("animations {\n");
    for line in anims.sequence_values::<String>() {
        let _ = writeln!(out, "    {}", line?);
    }
    out.push_str("}\n");
    let execs: Table = rec.get("execs")?;
    for cmd in execs.sequence_values::<String>() {
        let _ = writeln!(out, "exec-once = {}", cmd?);
    }
    let binds: Table = rec.get("binds")?;
    let mut unmapped: Vec<String> = Vec::new();
    for bind in binds.sequence_values::<Table>() {
        let bind = bind?;
        let key: String = bind.get("key")?;
        let dsp: String = bind.get("dsp")?;
        let args: Value = bind.get("args")?;
        let repeat: bool = bind.get::<Option<bool>>("rep")?.unwrap_or(false);
        match bind_line(&key, &dsp, &args, repeat) {
            Some(line) => {
                let _ = writeln!(out, "{line}");
            }
            None if !unmapped.contains(&dsp) => unmapped.push(dsp),
            None => {}
        }
    }
    if !unmapped.is_empty() {
        notes.push(format!(
            "hyprland.lua: skipped binds for {}",
            unmapped.join(", ")
        ));
    }
    let rules: Table = rec.get("rules")?;
    for line in rule_lines(&rules)? {
        let _ = writeln!(out, "{line}");
    }
    Ok(out)
}

/// One `hl.config` table as nested `.conf` blocks. `col = { a = .. }` is
/// written as `col.a = ..`, as in the `.conf` format.
fn write_block(out: &mut String, table: &Table, depth: usize) -> mlua::Result<()> {
    let mut entries: Vec<(String, Value)> = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (k, v) = pair?;
        if let Value::String(k) = k {
            entries.push((k.to_string_lossy(), v));
        }
    }
    // Lua tables have no order; sort for stable output.
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let pad = "    ".repeat(depth);
    for (key, value) in entries {
        match &value {
            Value::Table(t) if key == "col" => {
                for pair in t.pairs::<String, Value>() {
                    let (k, v) = pair?;
                    if let Some(s) = scalar(&v) {
                        let _ = writeln!(out, "{pad}col.{k} = {s}");
                    }
                }
            }
            Value::Table(t) if is_list(t) => {
                let items: Vec<String> = t
                    .sequence_values::<Value>()
                    .filter_map(|v| v.ok().as_ref().and_then(scalar))
                    .collect();
                let _ = writeln!(out, "{pad}{key} = {}", items.join(" "));
            }
            Value::Table(t) => {
                let _ = writeln!(out, "{pad}{key} {{");
                write_block(out, t, depth + 1)?;
                let _ = writeln!(out, "{pad}}}");
            }
            v => {
                if let Some(s) = scalar(v) {
                    let _ = writeln!(out, "{pad}{key} = {s}");
                }
            }
        }
    }
    Ok(())
}

fn is_list(t: &Table) -> bool {
    t.raw_len() > 0
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::Boolean(b) => Some(b.to_string()),
        Value::Integer(i) => Some(i.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.to_string_lossy()),
        _ => None,
    }
}

fn field(args: &Value, name: &str) -> Option<String> {
    match args {
        Value::Table(t) => t.get::<Value>(name).ok().as_ref().and_then(scalar),
        _ => None,
    }
}

/// `"SUPER + SHIFT + left"` and a dispatcher as a `.conf` `bind` line.
fn bind_line(key: &str, dsp: &str, args: &Value, repeat: bool) -> Option<String> {
    let parts: Vec<&str> = key
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let (&key, mods) = parts.split_last()?;
    // Drags are built in; the wheel (`mouse_down`) is an ordinary bind.
    if key.to_ascii_lowercase().starts_with("mouse:") {
        return None;
    }
    let text = || scalar(args).or_else(|| field(args, "name"));
    let (name, arg) = match dsp {
        "exec_cmd" => ("exec", text()?),
        "global" => ("global", text()?),
        "focus" => match (field(args, "direction"), field(args, "workspace")) {
            (Some(d), _) => ("movefocus", d),
            (None, Some(w)) => ("workspace", w),
            _ => return None,
        },
        "window.move" => {
            if let Some(d) = field(args, "direction") {
                ("movewindow", d)
            } else if let Some(w) = field(args, "workspace") {
                let silent = field(args, "follow").as_deref() == Some("false");
                (
                    if silent {
                        "movetoworkspacesilent"
                    } else {
                        "movetoworkspace"
                    },
                    w,
                )
            } else if let Some(d) = field(args, "into_group") {
                ("moveintogroup", d)
            } else if field(args, "out_of_group").as_deref() == Some("true") {
                ("moveoutofgroup", String::new())
            } else {
                return None;
            }
        }
        "window.cycle_next" => {
            let prev = field(args, "next").as_deref() == Some("false");
            ("cyclenext", if prev { "prev" } else { "" }.to_owned())
        }
        "window.swap" => ("swapwindow", field(args, "direction")?),
        // Dwindle layout messages: `togglesplit`, `splitratio +0.1`.
        "layout" => {
            let msg = text()?;
            let (cmd, rest) = msg.split_once(' ').unwrap_or((msg.as_str(), ""));
            match cmd {
                "togglesplit" => ("togglesplit", String::new()),
                "splitratio" => ("splitratio", rest.trim().to_owned()),
                _ => return None,
            }
        }
        "window.float" => ("togglefloating", String::new()),
        "window.fullscreen" => {
            let maximized = field(args, "mode").as_deref() == Some("maximized");
            ("fullscreen", if maximized { "1" } else { "0" }.to_owned())
        }
        "window.drag" => ("movewindow", String::new()),
        "window.resize" if args.is_nil() => ("resizewindow", String::new()),
        "window.close" => ("killactive", String::new()),
        "window.pin" => ("pin", String::new()),
        "window.center" => ("centerwindow", String::new()),
        "group.toggle" => ("togglegroup", String::new()),
        "group.next" => ("changegroupactive", "f".to_owned()),
        "group.prev" => ("changegroupactive", "b".to_owned()),
        "group.lock" => ("lockactivegroup", "toggle".to_owned()),
        "workspace.toggle_special" => ("togglespecialworkspace", text().unwrap_or_default()),
        _ => return None,
    };
    let flag = match name {
        "movewindow" | "resizewindow" if arg.is_empty() => "m",
        _ if repeat => "e",
        _ => "",
    };
    Some(format!(
        "bind{flag} = {}, {key}, {name}, {arg}",
        mods.join(" ")
    ))
}

/// Window rules as `windowrule` lines in Hyprland's own form, so one reader
/// applies rules from both config formats. Rules switched off with
/// `set_enabled(false)` are left out.
fn rule_lines(rules: &Table) -> mlua::Result<Vec<String>> {
    let mut out = Vec::new();
    for rule in rules.sequence_values::<Table>() {
        let rule = rule?;
        if rule.get::<bool>("__disabled").unwrap_or(false) {
            continue;
        }
        let Ok(m) = rule.get::<Table>("match") else {
            continue;
        };
        let mut parts = Vec::new();
        for pair in m.pairs::<String, Value>() {
            let (k, v) = pair?;
            parts.push(format!("match:{k} {}", scalar(&v).unwrap_or_default()));
        }
        for pair in rule.pairs::<String, Value>() {
            let (k, v) = pair?;
            if matches!(k.as_str(), "match" | "name") || k.starts_with("__") {
                continue;
            }
            if let Some(v) = scalar(&v) {
                parts.push(format!("{k} {v}"));
            }
        }
        out.push(format!("windowrule = {}", parts.join(", ")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(files: &[(&str, &str)]) -> (String, Vec<String>) {
        static RUN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("termielle-hypr-lua-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, text) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let result = lua_config_to_conf(&dir.join("hyprland.lua")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let home = std::env::var("USERPROFILE").unwrap();
        assert!(
            !Path::new(&home).join("never-written.lua").exists(),
            "the config wrote to disk"
        );
        result
    }

    #[test]
    fn records_settings_binds_rules_and_start_commands() {
        let (conf, notes) = run(&[
            (
                "hyprland.lua",
                r#"
                local vars = require("variables")
                local f = io.open(os.getenv("HOME") .. "/never-written.lua", "w")
                f:write("return 1"); f:close()
                hl.config({ general = { gaps_in = vars.gap, layout = "dwindle",
                    col = { active_border = "rgba(ff0000ff)" } },
                    decoration = { rounding = 10, blur = { size = 4 } } })
                hl.on("hyprland.start", function() hl.exec_cmd("foot --server") end)
                hl.bind("SUPER + T", hl.dsp.exec_cmd("foot"))
                hl.bind("SUPER + SHIFT + left", hl.dsp.window.move({ direction = "left" }))
                hl.bind("SUPER + 2", function() hl.dispatch(hl.dsp.focus({ workspace = hl.get_active_workspace().id + 1 })) end)
                hl.bind("SUPER + mouse:272", hl.dsp.window.drag())
                hl.bind("SUPER + N", hl.dsp.global("caelestia:sidebar"))
                hl.bind("SUPER + X", hl.dsp.something.new())
                hl.window_rule({ match = { class = "foot|equibop" }, tag = "+float" })
                hl.window_rule({ match = { title = ".* Properties" }, tag = "+float" })
                hl.window_rule({ match = { tag = "float" }, float = true })
                hl.window_rule({ match = { fullscreen = false }, opacity = "0.9" })
                hl.window_rule({ match = { class = "btop" }, workspace = "special:sysmon" })
                hl.env("XCURSOR_SIZE", "24")
                hl.monitor({ output = "" })
                hl.curve("std", { type = "bezier", points = { { 0.2, 0 }, { 0, 1 } } })
                hl.curve("easy", { type = "spring", mass = 1, stiffness = 238.1, damping = 24.2 })
                hl.animation({ leaf = "workspaces", enabled = true, speed = 5, bezier = "std", style = "slidevert" })
                hl.animation({ leaf = "windows", enabled = true, speed = 4.79, spring = "easy" })
            "#,
            ),
            ("variables.lua", "return { gap = 5 }"),
        ]);
        for want in [
            "gaps_in = 5",
            "col.active_border = rgba(ff0000ff)",
            "rounding = 10",
            "    blur {",
            "exec-once = foot --server",
            "bind = SUPER, T, exec, foot",
            "bind = SUPER SHIFT, left, movewindow, left",
            "bind = SUPER, 2, workspace, 2",
            "bind = SUPER, N, global, caelestia:sidebar",
        ] {
            assert!(conf.contains(want), "missing {want:?} in:\n{conf}");
        }
        assert!(!conf.contains("mouse:"), "mouse drags are skipped");
        // Rules reach the conf reader, which resolves the tag and keeps
        // the opacity rule for windows that are not fullscreen.
        let parsed =
            crate::dotfiles::parse_hyprland_str(&conf, crate::dotfiles::ImportOptions::default());
        assert!(parsed.notes.is_empty(), "{:?}", parsed.notes);
        let (workspaces, curve) = parsed.animations.get("workspacesIn").unwrap();
        assert_eq!(workspaces.style, "slidevert");
        assert_eq!(curve, crate::animation::Curve::Bezier([0.2, 0.0, 0.0, 1.0]));
        assert!(matches!(
            parsed.animations.get("windowsIn").unwrap().1,
            crate::animation::Curve::Spring { .. }
        ));
        let rules = parsed.rules;
        let float =
            |r: &&crate::rules::WindowRule| r.action == Some(crate::rules::RuleAction::Float);
        assert_eq!(rules.iter().filter(float).count(), 2, "{rules:?}");
        assert!(
            rules
                .iter()
                .any(|r| r.process.as_deref() == Some("foot|equibop"))
        );
        assert!(
            rules
                .iter()
                .any(|r| r.title_contains.as_deref() == Some("^(?:.* Properties)$"))
        );
        assert!(rules.iter().any(|r| r.process.as_deref() == Some("btop")
            && r.special_workspace.as_deref() == Some("sysmon")));
        assert_eq!(rules.len(), 4, "{rules:?}");
        assert!(
            notes.iter().any(|n| n.contains("something.new")),
            "{notes:?}"
        );
    }

    #[test]
    fn rules_switched_off_are_left_out_and_configs_can_find_their_folder() {
        // ML4W floats every window only in its "floating" mode.
        let (conf, notes) = run(&[(
            "hyprland.lua",
            r#"
            local here = debug.getinfo(1, "S").source:match("^@(.*)[/\\]")
            assert(here, "no source path")
            assert(io.open(here .. "/.", "r"), "a folder must open")
            assert(not io.open(here .. "/missing/.", "r"))
            local all = hl.window_rule({ match = { class = ".*" }, float = true })
            all:set_enabled(false)
            hl.window_rule({ match = { class = "mpv" }, float = true })
            -- Calls the reader doesn't know keep working: handles and queries.
            hl.layer_rule({ match = { namespace = "rofi" }, blur = true }):set_enabled(false)
            assert(hl.get_active_special_workspace() == nil)
        "#,
        )]);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(!conf.contains(".*"), "{conf}");
        assert!(conf.contains("match:class mpv"), "{conf}");
    }

    #[test]
    fn a_failing_config_keeps_what_ran_and_runaway_loops_stop() {
        let (conf, notes) = run(&[(
            "hyprland.lua",
            "hl.config({ general = { gaps_out = 7 } })\nerror('boom')",
        )]);
        assert!(conf.contains("gaps_out = 7"));
        assert!(notes.iter().any(|n| n.contains("boom")));
        let (_, notes) = run(&[("hyprland.lua", "while true do end")]);
        assert!(notes.iter().any(|n| n.contains("too long")), "{notes:?}");
    }

    #[test]
    fn the_dir_reader_keeps_static_values_and_adds_the_run() {
        let dir = std::env::temp_dir().join(format!("termielle-hypr-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("variables.lua"),
            "return {\n    terminal = \"foot\",\n    windowGapsOut = 4,\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("hyprland.lua"),
            "local v = require('variables')\nhl.config({ general = { gaps_out = 9 } })\n\
             hl.exec_cmd('gsettings set a b')\nhl.exec_cmd('/usr/lib/agent')\n\
             hl.bind('SUPER + Q', hl.dsp.window.close())\n",
        )
        .unwrap();
        let imp = crate::dotfiles::parse_hyprland_lua_dir(
            &dir,
            crate::dotfiles::ImportOptions::default(),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(imp.terminal.as_deref(), Some("foot"));
        assert_eq!(imp.gaps_out, Some(9), "the run wins over variables.lua");
        assert!(
            imp.exec_once.is_empty(),
            "Linux-only commands are dropped: {:?}",
            imp.exec_once
        );
        assert_eq!(imp.keybinds.len(), 1);
    }
}
