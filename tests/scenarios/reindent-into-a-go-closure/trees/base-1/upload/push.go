package upload

import (
	"context"
	"fmt"
	"io"
	"os"
)

// Push uploads every file in paths to the bucket, one after another.
func Push(ctx context.Context, bucket Bucket, paths []string) error {
	for _, path := range paths {
		file, err := os.Open(path)
		if err != nil {
			return fmt.Errorf("open %s: %w", path, err)
		}
		if _, err := io.Copy(bucket.Writer(ctx, path), file); err != nil {
			return fmt.Errorf("upload %s: %w", path, err)
		}
	}
	return nil
}
