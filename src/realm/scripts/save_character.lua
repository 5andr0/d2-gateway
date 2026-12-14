
local revision = redis.call('GET', KEYS[2]) or '0'
if revision ~= ARGV[1] or redis.call('GET', KEYS[1]) ~= ARGV[5] then
    return false
end
for index = 3, 4 do
    local kind = redis.call('TYPE', KEYS[index]).ok
    if kind ~= 'none' and kind ~= 'set' then
        return redis.error_reply('invalid character save index type')
    end
end
if redis.acl_check_cmd and not (
    redis.acl_check_cmd('INCR', KEYS[2]) and
    redis.acl_check_cmd('SET', KEYS[1], ARGV[4]) and
    redis.acl_check_cmd('SADD', KEYS[3], ARGV[2]) and
    redis.acl_check_cmd('SADD', KEYS[4], ARGV[3])
) then
    return redis.error_reply('insufficient character save permissions')
end
redis.call('INCR', KEYS[2])
redis.call('SET', KEYS[1], ARGV[4])
redis.call('SADD', KEYS[3], ARGV[2])
redis.call('SADD', KEYS[4], ARGV[3])
return redis.call('GET', KEYS[2])
