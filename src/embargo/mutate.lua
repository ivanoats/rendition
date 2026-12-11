-- KEYS[1] is the embargo record. Admin mutations include a same-slot audit stream.
local action, expected, record, deadline = ARGV[1], ARGV[2], ARGV[3], ARGV[4]
local current = redis.call('GET', KEYS[1])
if action == 'create' and current then return 0 end
if action ~= 'create' and not current then return -1 end
if action == 'update' and current ~= expected then return 0 end

local write
if action == 'delete' then
    write = {'DEL', KEYS[1]}
else
    local now = redis.call('TIME')
    if tonumber(deadline) <= tonumber(now[1])*1000 + math.floor(tonumber(now[2])/1000) then return -2 end
    write = {'SET', KEYS[1], record, 'PXAT', deadline}
end
if KEYS[2] then
    -- Redis scripts do not roll back earlier commands on an error. Verify write
    -- permission first, then append the audit entry before changing the record.
    if not redis.acl_check_cmd(unpack(write)) then return redis.error_reply('write denied') end
    redis.call('XADD', KEYS[2], '*', 'action', action, 'path', ARGV[5],
               'actor', ARGV[6], 'request_id', ARGV[7], 'before', current or '', 'after', record)
end
redis.call(unpack(write))
return 1
