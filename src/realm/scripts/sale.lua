
local key = KEYS[#KEYS]
local id, weight, threshold = unpack(ARGV, #ARGV - 2)
local terms = weight .. ':' .. threshold .. ':'
local receipt = redis.call('HGET', key, id)
if receipt and not save_character then
    if string.sub(receipt, 1, #terms) ~= terms then
        return redis.error_reply('conflicting sale')
    end
    return string.sub(receipt, #terms + 1)
end

local limit = 4294967295
local function pair(value)
    if not value then return nil, nil end
    local a, b = string.match(value, '^(%d+):(%d+)$')
    if not a or tostring(tonumber(a)) ~= a or tostring(tonumber(b)) ~= b then
        return nil, nil
    end
    return tonumber(a), tonumber(b)
end
local sold, epoch, progress, target = 0, 0, 0, 0
local head = redis.call('HGET', key, 'head')
if head then
    sold, epoch = pair(head)
    progress, target = pair(redis.call('HGET', key, 'cycle'))
    if not sold or sold == 0 or sold > limit or not epoch or epoch > limit
        or not progress or not target or target > limit
        or (progress == 0 and target ~= 0) or (progress > 0 and progress >= target)
        or redis.call('HGET', key, tostring(sold)) ~= tostring(epoch) then
        return redis.error_reply('invalid sale ledger')
    end
elseif redis.call('HLEN', key) ~= 0 then
    return redis.error_reply('missing sale head')
end

-- Keep the existing id receipt readable by standalone submitters. A separate field
-- binds that receipt to the seller and both save images without retaining save blobs.
local binding = 'save:' .. id
local function fingerprint(value)
    return redis.sha1hex(ARGV[3] .. ':' .. ARGV[1] .. ':' .. redis.sha1hex(ARGV[5])
        .. ':' .. redis.sha1hex(ARGV[4]) .. ':' .. value)
end
if save_character then
    local revision = redis.call('GET', KEYS[2])
    if receipt then
        if revision ~= ARGV[6] or string.sub(receipt, 1, #terms) ~= terms
            or redis.call('HGET', key, binding) ~= fingerprint(receipt)
            or redis.call('GET', KEYS[1]) ~= ARGV[4] then
            return false
        end
        local n, e = pair(string.sub(receipt, #terms + 1))
        if not n or n == 0 or n > sold or e > epoch
            or redis.call('HGET', key, tostring(n)) ~= tostring(e) then
            return redis.error_reply('invalid sale receipt')
        end
        return revision
    end
    -- First writes share the ordinary save fence, including version zero for a
    -- cache entry without a revision key. The save must match byte for byte.
end
if redis.call('HGET', key, binding) then
    return redis.error_reply('missing sale receipt')
end

local proposal = tonumber(threshold)
progress = progress + tonumber(weight)
if target == 0 then target = proposal end
if progress >= target then
    epoch = epoch + 1
    progress = progress - target
    -- Excess weight starts the next cycle with this sale's proposal.
    target = proposal
    epoch = epoch + math.floor(progress / target)
    progress = progress % target
end
if progress == 0 then target = 0 end
sold = sold + 1
if sold > limit or epoch > limit then
    return redis.error_reply('sale counter exhausted')
end
if redis.call('HGET', key, tostring(sold)) then
    return redis.error_reply('sale sequence already exists')
end
local cursor = sold .. ':' .. epoch
local write = {'HSET', key, 'head', cursor, 'cycle', progress .. ':' .. target,
               id, terms .. cursor, tostring(sold), tostring(epoch)}
local result = cursor
if save_character then
    table.insert(write, binding)
    table.insert(write, fingerprint(terms .. cursor))
    if redis.acl_check_cmd and not redis.acl_check_cmd(unpack(write)) then
        return redis.error_reply('insufficient sale permissions')
    end
    result = save_character()
    if type(result) ~= 'string' then return result end
end
redis.call(unpack(write))
return result
