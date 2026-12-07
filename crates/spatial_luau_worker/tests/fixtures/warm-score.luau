local spatial = require("spatial")
return spatial.enricher {
  enrich = function(batch)
    local out = {}
    for _, item in ipairs(batch.items) do
      local w, h = item.facets["std.width"], item.facets["std.height"]
      if not (w and h) then
        out[#out + 1] = item:result { state = "n/a", reason = "no size" }
      else
        out[#out + 1] = item:result { scores = { warm = math.min(w / math.max(h, 1) / 2, 1) } }
      end
    end
    return out
  end,
}
