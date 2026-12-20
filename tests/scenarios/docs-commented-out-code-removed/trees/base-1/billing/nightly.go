package billing

import (
	"context"
	"time"
)

// RunNightly charges every subscription due today, once a day at two in the morning.
func RunNightly(ctx context.Context, store Store, charger Charger) error {
	for {
		next := nextRun(time.Now())
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(time.Until(next)):
		}
		due, err := store.DueOn(ctx, next)
		if err != nil {
			return err
		}
		// for _, subscription := range due {
		// 	if subscription.Paused {
		// 		continue
		// 	}
		// 	charger.Charge(ctx, subscription)
		// }
		chargeAll(ctx, charger, due)
	}
}
