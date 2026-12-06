-- 30 records, then 60, 100, 20 more before the first (keyed, they take free copies; without key,
-- every record moves), and 180.
local said, plain = {}, {}
local function to(n)
    for i = #said + 1, n do said[i] = { id = i, n = i }; plain[i] = { n = i } end
    model.said = said
    model.plain = plain
end
to(30)
on("g1", function() to(60) end)
on("g2", function() to(100) end)
on("g3", function() to(180) end)
on("pre", function()
    local s2, p2 = {}, {}
    for i = 1, 20 do s2[i] = { id = 1000 + i, n = 1000 + i }; p2[i] = { n = 1000 + i } end
    for _, m in said do table.insert(s2, m) end
    for _, m in plain do table.insert(p2, m) end
    said, plain = s2, p2
    model.said = said
    model.plain = plain
end)
