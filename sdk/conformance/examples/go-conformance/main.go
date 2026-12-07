package main

import (
	"context"
	"fmt"
	"log"
	"math"
	"os"
	"time"

	spatial "github.com/poipoi300/Mixed-Media-Spatial-Renderer/viewer/sdk/go"
)

func main() {
	plugin := spatial.New(
		spatial.WithID("go-conformance"),
		spatial.WithAlias("goconf"),
		spatial.WithVersion("0.1.0"),
	)

	plugin.HandleEnricher("conformance", func(ctx context.Context, _ *spatial.Context, batch *spatial.EnrichBatchParams) (*spatial.EnrichBatchResult, error) {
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
		results := make([]spatial.EnrichItemOutput, 0, len(batch.Items))
		for _, item := range batch.Items {
			if ctx.Err() != nil {
				return nil, ctx.Err()
			}
			if item.ItemKey == "poison:crash" {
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

	plugin.HandleLayout("conformance", "Conformance Grid", func(_ context.Context, _ *spatial.Context, params *spatial.LayoutProjectParams) (*spatial.LayoutProjectResult, error) {
		xs, err := params.NumericColumn("std.x")
		if err != nil {
			return nil, err
		}
		cats, err := params.CategoricalColumn("conformance.group")
		if err != nil {
			return nil, err
		}
		pts := make([]spatial.LayoutPointOutput, len(params.ItemIDs))
		for i, id := range params.ItemIDs {
			x := xs[i]
			if math.IsNaN(float64(x)) {
				x = float32(i)
			}
			y := float32(0.0)
			if cats[i] != nil {
				y = 1.0
			}
			xLabel := fmt.Sprintf("%.2f", x)
			pts[i] = spatial.LayoutPointOutput{
				ItemID:           id,
				Position:         [3]float32{x, y, 0},
				CoordinateLabels: [3]*string{&xLabel, cats[i], nil},
			}
		}
		axX := "X"
		axY := "Group"
		return &spatial.LayoutProjectResult{
			FrameID:    "conformance-v1",
			AxisLabels: [3]*string{&axX, &axY, nil},
			Points:     pts,
			Summary:    fmt.Sprintf("%d items", len(pts)),
		}, nil
	})

	if err := plugin.Run(); err != nil {
		log.Fatal(err)
	}
}
