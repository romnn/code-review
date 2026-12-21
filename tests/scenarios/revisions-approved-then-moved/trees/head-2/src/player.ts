import { formatDuration } from "./time/duration";

export function trackLabel(title: string, seconds: number): string {
  return `${title} (${formatDuration(seconds)})`;
}
