
if redis.call('GET', KEYS[1]) ~= ARGV[1] or redis.call('PTTL', KEYS[1]) <= 0
    or redis.call('EXISTS', KEYS[2], KEYS[3]) ~= 0 then
    return 0
end
if redis.acl_check_cmd and not (redis.acl_check_cmd('PEXPIRE', KEYS[2], ARGV[3])
    and redis.acl_check_cmd('RPUSH', KEYS[2], ARGV[2])) then
    return redis.error_reply('insufficient game queue permissions')
end
-- Record the identity before JOIN can reach the game server, including
-- when the gateway loses the acknowledgment or exits during the exchange.
if ARGV[4] ~= '' then redis.call('SADD', KEYS[4], ARGV[4]) end
redis.call('RPUSH', KEYS[2], ARGV[2])
return redis.call('PEXPIRE', KEYS[2], ARGV[3])
