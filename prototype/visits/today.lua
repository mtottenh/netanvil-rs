-- One request at a time and a look at each response, as Lua plugins can do today. The requests are
-- of the same kind as in simple.lua.
local base = (BASES)[1]
local tokens, seen = {}, 0
function on_response(r)
    seen = seen + 1
    if r.status == 200 and r.headers then tokens[seen % 5000] = r.headers["content-type"] end
end
function generate(ctx)
    local user = "user" .. (ctx.request_id % 5000)
    return { method = "GET", url = base .. "/products?page=" .. (ctx.request_id % 5 + 1) .. "&user=" .. user,
        headers = { Authorization = "Bearer token-of-" .. user } }
end
