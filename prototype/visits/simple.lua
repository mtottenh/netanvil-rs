-- Log in, look at five pages, put something into the cart. No forms, no JSON.
local bases, think = BASES, PAUSE

-- Uniformly distributed, so that the sessions do not march in step.
local function pause(s) s:later(think * (0.5 + math.random())) end

function session(s)
    local user = "user" .. s.id
    local base = bases[1 + s.id % #bases]
    local r = s:request{ method = "POST", url = base .. "/login",
        body = "user=" .. user .. "&password=secret" }
    if r.status ~= 200 then return end
    local headers = { Authorization = "Bearer " .. r.headers["x-token"] }
    pause(s)
    for page = 1, 5 do
        r = s:request{ method = "GET", url = base .. "/products?page=" .. page .. "&user=" .. user,
            headers = headers }
        if r.status ~= 200 then return end
        pause(s)
    end
    s:request{ method = "POST", url = base .. "/cart?user=" .. user, headers = headers,
        body = "product=17" }
end
