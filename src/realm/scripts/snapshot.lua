
if redis.call('SCARD', KEYS[1]) ~= #ARGV - 2 then return false end
local rows = {}
for i = 3, #ARGV do
    local name = ARGV[i]
    if redis.call('SISMEMBER', KEYS[1], name) == 0 then return false end
    local k = 2 + (i - 3) * 3
    local owner = redis.call('GET', KEYS[k+2])
    -- Older game-host records have an account index but no name reservation.
    if (not owner or owner == ARGV[1] .. '/' .. name)
        and redis.call('STRLEN', KEYS[k]) <= 19
        and redis.call('STRLEN', KEYS[k+1]) < tonumber(ARGV[2]) then
        rows[#rows+1] = redis.call('MGET', KEYS[k], KEYS[k+1])
    else
        rows[#rows+1] = {false, false}
    end
end
return rows
