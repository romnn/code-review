package queue

import (
	"context"
	"errors"
	"log/slog"
	"time"
)

// Worker takes jobs off a channel and runs them one at a time.
type Worker struct {
	jobs    <-chan Job
	retries int
	backoff time.Duration
	logger  *slog.Logger
}

// NewWorker returns a worker reading from jobs.
func NewWorker(jobs <-chan Job, logger *slog.Logger) *Worker {
	return &Worker{jobs: jobs, retries: 3, backoff: 200 * time.Millisecond, logger: logger}
}

// Run handles jobs until the context ends or the channel closes.
func (w *Worker) Run(ctx context.Context) error {
	for {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case job, ok := <-w.jobs:
			if !ok {
				return nil
			}
			w.handle(ctx, job)
		}
	}
}

func (w *Worker) handle(ctx context.Context, job Job) {
	var err error
	for attempt := 0; attempt < w.retries; attempt++ {
		if err = job.Do(ctx); err == nil {
			return
		}
		if errors.Is(err, ErrPermanent) {
			break
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(w.backoff << attempt):
		}
	}
	w.logger.Error("job failed", "id", job.ID(), "err", err)
}
