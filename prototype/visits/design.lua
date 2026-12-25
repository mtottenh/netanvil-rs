-- The visit of section 4 of the design, word for word: from `steps` on. What comes before it stands
-- in for the API that is still to be built. NATIVE is in netanvil-plugin-luajit/src/session.rs.
local bases, median = BASES, PAUSE
local R = { json = function(r) return NATIVE.json(r.body) end }
R.__index = R
local S = {}
S.__index = S
function S:send(method, path, o)
    local headers, body = o.headers, nil
    if o.form then
        body, headers = NATIVE.form(o.form), { ["Content-Type"] = "application/x-www-form-urlencoded" }
    elseif o.json then
        body, headers = NATIVE.to_json(o.json), { Authorization = o.headers.Authorization, ["Content-Type"] = "application/json" }
    end
    local mark = method == "GET" and "&user=" or "?user="
    local r = self.s:request { method = method, url = self.base .. path .. mark .. self.user.name, headers = headers, body = body }
    return setmetatable(r, R)
end
function S:post(step, path, o) return self:send("POST", path, o) end
function S:get(step, path, o) return self:send("GET", path, o) end
function S:think(t)
    -- The same pauses, shorter: 3 s of the design are `median` here.
    if type(t) == "table" then
        local normal = math.sqrt(-2 * math.log(1 - math.random())) * math.cos(2 * math.pi * math.random())
        t = t.median * math.exp(math.log(t.p95 / t.median) / 1.645 * normal)
    end
    self.s:later(t * median / 3)
end
function S:random(a, b) if a then return math.random(a, b) end return math.random() end

steps = { "login", "browse", "buy" }
function session(s)
    local r = s:post("login", "/login", { form = { user = s.user.name, password = s.user.password } })
    local auth = { Authorization = "Bearer " .. r:json().token }
    for page = 1, s:random(1, 5) do
        s:think { median = 3, p95 = 12 }
        s:get("browse", "/products?page=" .. page, { headers = auth })
    end
    if s:random() < 0.6 then
        s:think(5)
        s:post("buy", "/orders", { headers = auth, json = { product = 17 } })
    end
end

local visit = session
function session(s)
    return visit(setmetatable({
        s = s,
        user = { name = "user" .. s.id, password = "s&cret" },
        base = bases[1 + s.id % #bases],
    }, S))
end
