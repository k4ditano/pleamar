-- The window: a thousand records, a slice of 40 from where it starts, of 100 once `grow` comes
-- (past the rows made); every twentieth record is marked.
local TOTAL, WINDOW = 1000, 40
fact["wl.total"] = TOTAL
local shown = -1
local function show(from)
    from = math.max(0, math.min(from, TOTAL - WINDOW))
    if from == shown then return end
    shown = from
    local slice = {}
    for k = 1, WINDOW do slice[k] = { mark = (from + k - 1) % 20 == 0 } end
    model.win = slice
end
show(0)
on("fact:wl.first", function(first) show(first) end)

-- The chat: 40 records, 120 when `grow` comes; `hot` turns the third red, `fold` opens the second.
local items = {}
local function rec(i) return { id = i, hot = false, open = false } end
for i = 1, 40 do items[i] = rec(i) end
model.items = items

on("grow", function()
    for i = 41, 120 do items[i] = rec(i) end
    model.items = items
    WINDOW = 100
    local from = shown
    shown = -1
    show(from)
end)
on("hot", function()
    items[3].hot = true
    model.items = items
end)
on("fold", function()
    items[2].open = true
    model.items = items
end)
