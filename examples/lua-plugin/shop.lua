-- A first Lua plugin: the users of a small shop.
--
-- Nine requests in ten look at an item, the tenth orders one. If the server
-- hands out a session token, all further requests carry it.

local base  -- the URL of the shop
local token -- the session token, once the server has sent one

-- Called once on every core, with the values of --url.
function init(targets)
    base = targets[1]:gsub("/$", "")
end

-- Called for every request. Returns the request to send.
function generate(ctx)
    local user = ctx.request_id % 1000
    local item = ctx.request_id % 50

    local headers = { { "X-User", "user-" .. user } }
    if token then
        table.insert(headers, { "Authorization", "Bearer " .. token })
    end

    if ctx.request_id % 10 == 9 then
        table.insert(headers, { "Content-Type", "application/json" })
        return {
            method = "POST",
            url = base .. "/orders",
            headers = headers,
            body = string.format('{"user":%d,"item":%d}', user, item),
        }
    end

    return { method = "GET", url = base .. "/items/" .. item, headers = headers }
end

-- Optional: called with the result of every request.
function on_response(result)
    -- Names of response headers are in lower case.
    local new = result.headers and result.headers["x-session-token"]
    if new then
        token = new
    end
end
