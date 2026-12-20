export interface RetryOptions {
  attempts: number;
  baseDelayMs: number;
}

export async function withRetry<T>(run: () => Promise<T>, options: RetryOptions): Promise<T> {
  let lastError: unknown;
  for (let attempt = 0; attempt < options.attempts; attempt++) {
    try {
      return await run();
    } catch (error) {
      lastError = error;
      // TODO: add jitter, so clients that failed together do not retry together.
      await sleep(options.baseDelayMs * 2 ** attempt);
    }
  }
  throw lastError;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
