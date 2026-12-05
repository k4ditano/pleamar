local function fill(n, tag)
    local out = {}
    for i = 1, n do
        local r = {}
        for _, k in { "a", "b", "c", "d", "e", "f", "g", "h", "i", "j" } do r[k] = tag .. k .. i end
        out[i] = r
    end
    return out
end
local N = 60
model.ll = fill(N, "x")
after(1500, function() model.ll = fill(N, "y") end)
