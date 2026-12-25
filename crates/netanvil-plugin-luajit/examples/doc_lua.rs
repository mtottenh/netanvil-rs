//! PROTOTYPE: runs the Lua example of the design with a pretended session.
fn main() {
    let lua = mlua::Lua::new();
    let code = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    lua.load(&code).exec().unwrap();
    lua.load(r#"
        local S = {}; S.__index = S
        local function say(step, method, url, o) print(step, method, url, o and o.headers and o.headers.Authorization or "", o and o.form and o.form.user or "", o and o.json and o.json.product or "") return { json = function() return { token = "T7" } end } end
        function S:post(step, url, o) return say(step, "POST", url, o) end
        function S:get(step, url, o) return say(step, "GET", url, o) end
        function S:think(t) print("think", type(t) == "table" and ("median " .. t.median) or t) end
        function S:random(a, b) if a then return 2 end return 0.1 end
        session(setmetatable({ id = 1, user = { name = "ann", password = "x" } }, S))
        assert(#steps == 3)
    "#).exec().unwrap();
}
