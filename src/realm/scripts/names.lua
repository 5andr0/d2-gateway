
if redis.call('SCARD', KEYS[1]) > tonumber(ARGV[1]) then
    return redis.error_reply('oversized character roster')
end
return redis.call('SMEMBERS', KEYS[1])
