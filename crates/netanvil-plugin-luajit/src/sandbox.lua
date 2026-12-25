-- Runs once in every new Lua state, before the plugin's script.
--
-- Two things happen here. Globals that are not on the list below are removed,
-- so that a script reaches nothing outside its own state. And library
-- functions that can run for a long time in C, where the time limit cannot
-- interrupt them, or that call back into Lua from C, where endless recursion
-- would overflow the native stack, are replaced by versions that do neither.
--
-- Scripts can change every global, so the functions below only use locals.
--
-- The scripts run in LuaJIT or in Lua 5.4, whose libraries differ a little.

local host_log, host_find, host_find_plain = ...

local error, ipairs, pcall, select, setmetatable, tonumber, tostring, type =
    error, ipairs, pcall, select, setmetatable, tonumber, tostring, type
local is_54 = _VERSION == "Lua 5.4"
local native_unpack, concat, floor = unpack or table.unpack, table.concat, math.floor
local tointeger, getmetatable = math.tointeger, getmetatable
local native_find, native_match, native_gmatch, native_gsub =
    string.find, string.match, string.gmatch, string.gsub
local native_format, native_insert, sub = string.format, table.insert, string.sub
local rawget, rawset, native_date = rawget, rawset, os.date
local create, native_resume, running = coroutine.create, coroutine.resume, coroutine.running

---------------------------------------------------------------------------
-- What scripts can use
---------------------------------------------------------------------------

local allowed = {
    _G = true, _VERSION = true, assert = true, collectgarbage = true, error = true,
    getmetatable = true, ipairs = true, next = true, pairs = true, pcall = true,
    rawequal = true, rawget = true, rawset = true, select = true, setmetatable = true,
    tonumber = true, tostring = true, type = true, unpack = true,
    bit = { "arshift", "band", "bnot", "bor", "bswap", "bxor", "lshift", "rol", "ror",
            "rshift", "tobit", "tohex" },
    coroutine = { "create", "resume", "running", "status", "wrap", "yield" },
    math = { "abs", "acos", "asin", "atan", "atan2", "ceil", "cos", "cosh", "deg", "exp",
             "floor", "fmod", "frexp", "huge", "ldexp", "log", "log10", "max", "min", "modf",
             "pi", "pow", "rad", "random", "randomseed", "sin", "sinh", "sqrt", "tan", "tanh" },
    os = { "clock", "date", "difftime", "time" },
    string = { "byte", "char", "find", "format", "gmatch", "gsub", "len", "lower", "match",
               "rep", "reverse", "sub", "upper" },
    table = { "concat", "foreach", "foreachi", "getn", "insert", "maxn", "move", "remove",
              "sort" },
}

if is_54 then
    local function allow(library, members)
        local list = allowed[library] or {}
        for _, member in ipairs(members) do list[#list + 1] = member end
        allowed[library] = list
    end
    allowed.rawlen = true
    -- Without close: it runs handlers of the script, and after an interruption
    -- nothing could interrupt those.
    allow("coroutine", { "isyieldable" })
    allow("math", { "maxinteger", "mininteger", "tointeger", "type", "ult" })
    allow("string", { "pack", "packsize", "unpack" })
    allow("table", { "pack", "unpack" })
    allow("utf8", { "char", "charpattern", "codepoint", "codes", "len", "offset" })
end

local names = {}
for name in pairs(_G) do names[#names + 1] = name end
for _, name in ipairs(names) do
    local rule = allowed[name]
    if not rule then
        _G[name] = nil
    elseif rule ~= true then
        -- Changed in place: strings find their methods in the original table.
        local library, keep, members = _G[name], {}, {}
        for _, member in ipairs(rule) do keep[member] = true end
        for member in pairs(library) do members[#members + 1] = member end
        for _, member in ipairs(members) do
            if not keep[member] then library[member] = nil end
        end
    end
end

---------------------------------------------------------------------------
-- Patterns
---------------------------------------------------------------------------

-- The longest subject for which a match of a pattern with this many
-- repetitions stays cheap even if it has to backtrack completely.
local native_limits = { [0] = 100000, 2000, 100, 32, 16 }
local MAX_NATIVE_PATTERN = 100

local repetitions = {}
local known_patterns = 0

local function count_repetitions(p)
    local _, count = native_gsub(p, "[*+?-]", "")
    local _, scans = native_gsub(p, "%%[b%d]", "")
    count = count + scans
    if known_patterns >= 1000 then
        repetitions, known_patterns = {}, 0
    end
    repetitions[p] = count
    known_patterns = known_patterns + 1
    return count
end

local function is_cheap(s, p)
    if #p > MAX_NATIVE_PATTERN then return false end
    local limit = native_limits[repetitions[p] or count_repetitions(p)]
    return limit ~= nil and #s <= limit
end

-- The C functions accept numbers as strings and the other way around, and so
-- do the replacements. Anything else is left to the C functions, which raise
-- the usual error.
local function text(v)
    local t = type(v)
    if t == "string" then return v end
    if t == "number" then return tostring(v) end
end

local function is_invalid_number(v)
    if v == nil then return false end
    v = tonumber(v)
    return not v or (is_54 and not tointeger(v))
end

-- The byte offset at which a search starts, counted from one. In Lua 5.4, it is
-- nil if that is behind the end.
local function start_index(s, init)
    init = tonumber(init or 1)
    if init < 0 then init = #s + init + 1 end
    if not (init >= 1) then return 1 end
    if init > #s + 1 and is_54 then return nil end
    if init > #s then return #s + 1 end
    return floor(init)
end

local function checked(first, ...)
    if first == false then error(..., 0) end
    return first, ...
end

-- Returns the start and end of the match and its captures, or nil.
local function find_match(s, p, init, anchor)
    if not init then return nil end
    return checked(host_find(s, p, init, anchor))
end

function string.find(s, p, init, plain)
    local str, pat = text(s), text(p)
    if not str or not pat or is_invalid_number(init) then
        return native_find(s, p, init, plain)
    end
    if plain or not native_find(pat, "[%^%$%*%+%?%.%(%[%%%-]") then
        if #str * #pat <= 1000000 then return native_find(str, pat, init, true) end
        init = start_index(str, init)
        if not init then return nil end
        return host_find_plain(str, pat, init)
    end
    if is_cheap(str, pat) then return native_find(str, pat, init) end
    return find_match(str, pat, start_index(str, init), true)
end

-- The captures, or the whole match if there are none.
local function captures(s, from, to, ...)
    if from == nil then return nil end
    if select("#", ...) == 0 then return sub(s, from, to) end
    return ...
end

function string.match(s, p, init)
    local str, pat = text(s), text(p)
    if not str or not pat or is_invalid_number(init)
        or is_cheap(str, pat) then
        return native_match(s, p, init)
    end
    return captures(str, find_match(str, pat, start_index(str, init), true))
end

-- In Lua 5.4, an empty match directly behind the last match does not count.
local function is_repeated(from, to, last)
    return is_54 and from ~= nil and to < from and from == last
end

-- Only Lua 5.4 has the third parameter.
function string.gmatch(s, p, init)
    local str, pat = text(s), text(p)
    if not str or not pat or (is_54 and is_invalid_number(init)) or is_cheap(str, pat) then
        return native_gmatch(s, p, init)
    end
    -- The end of the last match, plus one.
    local position, last = is_54 and (start_index(str, init) or #str + 2) or 1, nil
    local function advance(from, to, ...)
        if is_repeated(from, to, last) then
            last = nil
            if from > #str then from = nil
            else return advance(find_match(str, pat, from + 1, false)) end
        end
        if from == nil then
            position = #str + 2
            return nil
        end
        last = to + 1
        if is_54 then position = last else position = to >= from and to + 1 or from + 1 end
        return captures(str, from, to, ...)
    end
    return function()
        if position > #str + 1 then return nil end
        return advance(find_match(str, pat, position, false))
    end
end

-- Splits a replacement string into literal text and capture numbers.
local function parse_replacement(r)
    local parts, from = {}, 1
    while true do
        local at = native_find(r, "%", from, true)
        if not at then break end
        if at > from then parts[#parts + 1] = sub(r, from, at - 1) end
        local c = sub(r, at + 1, at + 1)
        if native_find(c, "^%d") then
            c = c + 0
        elseif is_54 and c ~= "%" then
            c = false
        end
        parts[#parts + 1] = c
        from = at + 2
    end
    if from <= #r then parts[#parts + 1] = sub(r, from) end
    return parts
end

local function expand(parts, whole, ...)
    local count, out = select("#", ...), {}
    for i = 1, #parts do
        local part = parts[i]
        if part == false then error("invalid use of '%' in replacement string", 0) end
        if type(part) == "number" then
            if part == 0 or (part == 1 and count == 0) then
                part = whole
            elseif part > count then
                error("invalid capture index", 0)
            else
                part = tostring((select(part, ...)))
            end
        end
        out[i] = part
    end
    return concat(out)
end

local function replace_all(str, pat, repl, max_n)
    local kind, replacement = type(repl), text(repl)
    local parts = replacement and parse_replacement(replacement)
    local anchored = sub(pat, 1, 1) == "^"
    local out, size = {}, 0
    local position, copied, count, last = 1, 1, 0, nil

    local function replace(from, to, ...)
        if from == nil then return false end
        if is_repeated(from, to, last) then
            position, last = from + 1, nil
            return true
        end
        last = to + 1
        count = count + 1
        local whole = sub(str, from, to)
        local value
        if parts then
            value = expand(parts, whole, ...)
        else
            local key = whole
            if select("#", ...) > 0 then key = ... end
            if kind == "table" then
                value = repl[key]
            elseif select("#", ...) > 0 then
                value = repl(...)
            else
                value = repl(whole)
            end
            if not value then
                value = whole
            elseif not text(value) then
                error("invalid replacement value (a " .. type(value) .. ")", 0)
            end
        end
        if from > copied then
            size = size + 1
            out[size] = sub(str, copied, from - 1)
        end
        size = size + 1
        out[size] = value
        copied = to + 1
        if is_54 then position = last else position = to >= from and to + 1 or from + 1 end
        return true
    end

    while position <= #str + 1 and (max_n == nil or count < max_n) do
        if not replace(find_match(str, pat, position, true)) or anchored then break end
    end
    if copied <= #str then
        size = size + 1
        out[size] = sub(str, copied)
    end
    return concat(out), count
end

-- LuaJIT does not compile functions that create closures, so the common case
-- has its own function.
function string.gsub(s, p, repl, max_n)
    local str, pat, kind = text(s), text(p), type(repl)
    local replacement = text(repl)
    if not str or not pat or is_invalid_number(max_n)
        or not (replacement or kind == "table" or kind == "function")
        -- The native function would call back into the script from C. Without
        -- a metatable, reading a table does not.
        or (kind ~= "function" and (replacement or getmetatable(repl) == nil)
            and is_cheap(str, pat)) then
        return native_gsub(s, p, repl, max_n)
    end
    return replace_all(str, pat, repl, tonumber(max_n))
end

-- '%s' runs __tostring, which could call string.format again.
local function format_values(format, ...)
    local args, count = { ... }, select("#", ...)
    for i = 1, count do
        local kind = type(args[i])
        if kind == "table" or kind == "userdata" then args[i] = tostring(args[i]) end
    end
    return native_format(format, native_unpack(args, 1, count))
end

-- What is formatted without calling back into Lua.
local plain = { ["string"] = true, ["number"] = true, ["boolean"] = true, ["nil"] = true }

-- LuaJIT compiles neither the loop nor the table above, so it gets the common
-- numbers of arguments one by one.
function string.format(format, ...)
    local count = select("#", ...)
    local a, b, c, d = ...
    if count <= 4 and plain[type(a)] and plain[type(b)] and plain[type(c)]
        and plain[type(d)] then
        if count == 1 then return native_format(format, a) end
        if count == 2 then return native_format(format, a, b) end
        if count == 3 then return native_format(format, a, b, c) end
        if count == 4 then return native_format(format, a, b, c, d) end
    end
    return format_values(format, ...)
end

---------------------------------------------------------------------------
-- Tables
---------------------------------------------------------------------------

local function less_than(a, b) return a < b end

-- A merge sort. The native sort takes quadratic time for some inputs.
function table.sort(list, less)
    if type(list) ~= "table" then
        error("bad argument #1 to 'sort' (table expected, got " .. type(list) .. ")", 2)
    end
    if less == nil then
        less = less_than
    elseif type(less) ~= "function" then
        error("bad argument #2 to 'sort' (function expected, got " .. type(less) .. ")", 2)
    end
    local n = #list
    local source, target, width = list, {}, 1
    while width < n do
        local left = 1
        while left <= n do
            local middle, stop = left + width, left + 2 * width
            if middle > n + 1 then middle = n + 1 end
            if stop > n + 1 then stop = n + 1 end
            local i, j = left, middle
            for k = left, stop - 1 do
                if i < middle and (j >= stop or not less(source[j], source[i])) then
                    target[k] = source[i]
                    i = i + 1
                else
                    target[k] = source[j]
                    j = j + 1
                end
            end
            left = stop
        end
        source, target = target, source
        width = width * 2
    end
    if source ~= list then
        for i = 1, n do list[i] = source[i] end
    end
end

-- The native function moves elements in C. It also converts the position to 32
-- bits without a check, which turns large ones into negative ones. And the
-- length of a list with holes can be far larger than its number of elements.
function table.insert(list, ...)
    local position = select("#", ...) == 2 and type(list) == "table" and tonumber((...))
    if not position then return native_insert(list, ...) end
    local n = #list
    if not (position >= 1 and position <= n + 1) then
        error("bad argument #2 to 'insert' (position out of bounds)", 2)
    end
    if n - position < 1000 then return native_insert(list, ...) end
    position = floor(position)
    for i = n, position, -1 do rawset(list, i + 1, rawget(list, i)) end
    rawset(list, position, (select(2, ...)))
end

if is_54 then
    local native_remove, native_move, native_rep = table.remove, table.move, string.rep

    -- How many elements the native functions may handle at once.
    local MAX_ELEMENTS = 1000

    -- The native functions ask for the length themselves. A metatable could
    -- give them another answer.
    local function is_short(list, from, n)
        return getmetatable(list) == nil and n - from < MAX_ELEMENTS
    end

    local function position_of(name, n, position)
        position = tointeger(tonumber(position))
        if not position or not (position >= 1 and position <= n + 1) then
            error("bad argument #2 to '" .. name .. "' (position out of bounds)", 3)
        end
        return position
    end

    function table.insert(list, ...)
        if select("#", ...) ~= 2 or type(list) ~= "table" then
            return native_insert(list, ...)
        end
        local position, value = ...
        local n = #list
        position = position_of("insert", n, position)
        if is_short(list, position, n) then return native_insert(list, position, value) end
        for i = n, position, -1 do list[i + 1] = list[i] end
        list[position] = value
    end

    function table.remove(list, position)
        if type(list) ~= "table" then return native_remove(list, position) end
        local n = #list
        if position == nil or position == n then position = n
        else position = position_of("remove", n, position) end
        if is_short(list, position, n) then return native_remove(list, position) end
        local removed = list[position]
        while position < n do
            list[position] = list[position + 1]
            position = position + 1
        end
        list[position] = nil
        return removed
    end

    function table.move(a, from, to, target, b)
        local f, e, t = tointeger(from), tointeger(to), tointeger(target)
        -- Negative if the range is empty or too large for the native function.
        if not f or not e or not t or e - f < MAX_ELEMENTS then
            return native_move(a, from, to, target, b)
        end
        -- Checks the arguments without moving anything.
        local list = native_move(a, 1, 0, t, b)
        if t > e or t <= f or list ~= a then
            for i = 0, e - f do list[t + i] = a[f + i] end
        else
            for i = e - f, 0, -1 do list[t + i] = a[f + i] end
        end
        return list
    end

    -- The native function counts to n even if there is nothing to repeat.
    function string.rep(s, n, separator)
        if s == "" and (separator == nil or separator == "") and tonumber(n) then
            return ""
        end
        return native_rep(s, n, separator)
    end

    -- Nothing can interrupt finalizers.
    function _G.setmetatable(t, metatable)
        if type(metatable) == "table" and rawget(metatable, "__gc") ~= nil then
            error("finalizers (__gc) are not available", 2)
        end
        return setmetatable(t, metatable)
    end
end

---------------------------------------------------------------------------
-- Dates
---------------------------------------------------------------------------

local MAX_DATE_FORMAT = 1000

function os.date(format, time)
    local str = text(format)
    if str and #str > MAX_DATE_FORMAT then
        error("bad argument #1 to 'date' (format too long)", 2)
    end
    return native_date(format, time)
end

---------------------------------------------------------------------------
-- Coroutines
---------------------------------------------------------------------------

-- Every coroutine that resumes another one takes part of the native stack.
local MAX_NESTING = 100
local nesting = setmetatable({}, { __mode = "k" })

function coroutine.resume(co, ...)
    if type(co) == "thread" then
        local level = (nesting[running() or 0] or 0) + 1
        if level > MAX_NESTING then return false, "too many nested coroutines" end
        nesting[co] = level
    end
    return native_resume(co, ...)
end
local resume = coroutine.resume

local function unwrap(ok, ...)
    if not ok then error((...), 2) end
    return ...
end

function coroutine.wrap(f)
    local co = create(f)
    return function(...) return unwrap(resume(co, ...)) end
end

---------------------------------------------------------------------------
-- Errors and output
---------------------------------------------------------------------------

local function handle(handler, ok, ...)
    if ok then return true, ... end
    return false, handler((...))
end

-- The native handler runs inside the interruption when the time is up, where
-- it could not be interrupted again.
function xpcall(f, handler, ...)
    return handle(handler, pcall(f, ...))
end

function print(...)
    local parts = {}
    for i = 1, select("#", ...) do parts[i] = tostring((select(i, ...))) end
    host_log(concat(parts, "\t"))
end

---------------------------------------------------------------------------
-- How the host calls the script
---------------------------------------------------------------------------

local globals = _G
local context, result = {}, {}

-- Both reuse their tables, so that calls leave no garbage behind. The
-- functions are looked up every time because scripts may replace them.
return function(request_id, core_id, is_sampled, session_id)
    context.request_id = request_id
    context.core_id = core_id
    context.is_sampled = is_sampled
    context.session_id = session_id
    return globals.generate(context)
end, function(request_id, status, latency_ms, bytes_sent, response_size, err, headers, body)
    result.request_id = request_id
    result.status = status
    result.latency_ms = latency_ms
    result.bytes_sent = bytes_sent
    result.response_size = response_size
    result.error = err
    result.headers = headers
    result.body = body
    globals.on_response(result)
end,
-- PROTOTYPE: sessions as coroutines ------------------------------------------
(function()
    local yield = coroutine.yield
    local DONE, REQUEST, THINK = 0, 1, 2

    local Session = {}
    Session.__index = Session
    function Session:request(spec) return yield(REQUEST, spec) end
    function Session:think(seconds) yield(THINK, seconds) end
    -- The other way: no switch to the host. Only one session runs at a time, so
    -- one variable is enough. The host sends the next request that much later.
    local pause = 0
    function Session:later(seconds) pause = pause + seconds end

    -- By slot, so that the host needs no reference for each session.
    local threads = {}
    -- Coroutines that have finished a session and wait for the next one.
    local spare, spares = {}, 0

    local function body(session)
        while true do
            globals.session(session)
            session = yield(DONE)
        end
    end

    local function outcome(slot, ok, kind, value)
        if not ok then
            threads[slot] = nil
            error(kind, 0)
        end
        if kind == DONE then
            spares = spares + 1
            spare[spares] = threads[slot]
            threads[slot] = nil
        end
        return kind, value, pause
    end

    local function start(slot, id)
        pause = 0
        local thread
        if spares > 0 then
            thread = spare[spares]
            spare[spares] = nil
            spares = spares - 1
        else
            thread = create(body)
        end
        threads[slot] = thread
        return outcome(slot, native_resume(thread, setmetatable({ id = id }, Session)))
    end

    local function resume(slot)
        pause = 0
        return outcome(slot, native_resume(threads[slot]))
    end

    local function respond(slot, status, headers, body, err)
        pause = 0
        return outcome(slot, native_resume(threads[slot],
            { status = status, headers = headers, body = body, error = err }))
    end

    -- With the headers that the script asked for, here one.
    local function respond_one(slot, status, token, body, err)
        pause = 0
        return outcome(slot, native_resume(threads[slot],
            { status = status, headers = { ["x-token"] = token }, body = body, error = err }))
    end

    local function give_up(slot) threads[slot] = nil end

    return { start = start, resume = resume, respond = respond, respond_one = respond_one, give_up = give_up }
end)()
