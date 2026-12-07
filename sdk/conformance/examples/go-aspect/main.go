package main

import (
	"context"
	"flag"
	"log"
	"os"
	"time"

	spatial "github.com/poipoi300/Mixed-Media-Spatial-Renderer/viewer/sdk/go"
)

func main() {
	hooks := flag.Bool("conformance-hooks", false, "enable sleep/poison test hooks")
	flag.Parse()

	plugin := spatial.New(spatial.WithID("go-aspect"), spatial.WithAlias("aspect"), spatial.WithVersion("0.1.0"))
	plugin.HandleEnricher("aspect", func(ctx context.Context, _ *spatial.Context, batch *spatial.EnrichBatchParams) (*spatial.EnrichBatchResult, error) {
		if *hooks {
			if batch.ControlValues["poison"] == true {
				os.Exit(42)
			}
			if ms, ok := batch.ControlValues["sleep_ms"].(float64); ok && ms > 0 {
				select {
				case <-time.After(time.Duration(ms) * time.Millisecond):
				case <-ctx.Done():
					return nil, ctx.Err()
				}
			}
		}
		results := make([]spatial.EnrichItemOutput, 0, len(batch.Items))
		for _, item := range batch.Items {
			if *hooks && item.ItemKey == "poison:crash" {
				os.Exit(42)
			}
			if item.Repr.Width != nil && item.Repr.Height != nil && *item.Repr.Height > 0 {
				ratio := float32(*item.Repr.Width) / float32(*item.Repr.Height)
				results = append(results, item.Result(spatial.EnrichResultOptions{
					Attributes: map[string]any{"tag": "measured"},
					Scores:     map[string]float32{"aspect": ratio},
				}))
			} else {
				results = append(results, item.NotApplicableResult("missing dimensions"))
			}
		}
		return &spatial.EnrichBatchResult{Results: results}, nil
	})
	if err := plugin.Run(); err != nil {
		log.Fatal(err)
	}
}
