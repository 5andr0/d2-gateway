
if redis.call('EXISTS', KEYS[2]) ~= 0 then return 0 end
return redis.call('SETNX', KEYS[1], ARGV[1])
