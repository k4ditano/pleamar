-- 39 messages, then a 40th that grows by a word every 75 ms, 40 words, then stops.
local words = { "the", "tide", "comes", "in", "slowly,", "and", "every", "wave", "writes", "a", "line", "on", "the", "sand;", "then", "it", "goes." }
local list = {}
for i = 1, 39 do
    list[i] = { id = i, text = "message " .. i .. ": " .. string.rep("words here ", (i % 4) + 1), mine = (i % 3 == 0) }
end
list[40] = { id = 40, text = "", mine = false }
model.said = list
local reply, n = "", 0
every(75, function()
    if n >= 40 then return end
    n += 1
    reply = reply .. words[(n % #words) + 1] .. " "
    list[40] = { id = 40, text = reply, mine = false }
    model.said = list
end)
