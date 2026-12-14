
local revision, blob, owner, names, dirty = unpack(KEYS)
local member, name, limit, image, expected = unpack(ARGV)
local current = redis.call('GET', revision) or '0'
if current ~= '0' and not current:match('^[1-9]%d*$') then
    return redis.error_reply('invalid character revision')
end
local reservation = redis.call('GET', owner)
if expected then
    if (reservation and reservation ~= member)
        or redis.call('SISMEMBER', names, name) == 0
        or current ~= expected or redis.call('GET', blob) ~= image then return 0 end
else
    if reservation or redis.call('EXISTS', blob) ~= 0
        or redis.call('SCARD', names) >= tonumber(limit) then return 0 end
    for _, existing in ipairs(redis.call('SMEMBERS', names)) do
        if existing:lower() == name:lower() then return 0 end
    end
end
local kind = redis.call('TYPE', dirty).ok
if kind ~= 'none' and kind ~= 'set' then
    return redis.error_reply('invalid dirty index type')
end
local index = expected and 'SREM' or 'SADD'
local allowed = redis.acl_check_cmd
if allowed and not (
    allowed('INCR', revision) and allowed(index, names, name) and allowed(index, dirty, member)
    and ((expected and allowed('DEL', blob, owner))
        or (not expected and allowed('SET', blob, image) and allowed('SET', owner, member)))
) then
    return redis.error_reply('insufficient roster permissions')
end
redis.call('INCR', revision)
if expected then
    redis.call('DEL', blob, owner)
else
    redis.call('SET', blob, image)
    redis.call('SET', owner, member)
end
redis.call(index, names, name)
redis.call(index, dirty, member)
return 1
