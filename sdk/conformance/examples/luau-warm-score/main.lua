local spatial = require("spatial")

spatial.enricher("warm", function(batch)
    local results = {}
    for _, item in ipairs(batch.items) do
        local stats = spatial.image_rgb_mean(item.item_id, 0)
        if stats then
            local warm = (stats.r - stats.b) / 255.0
            table.insert(results, item:result({ scores = { warm = warm } }))
        else
            table.insert(results, item:result({ state = "n/a", reason = "unreadable image" }))
        end
    end
    return results
end)
