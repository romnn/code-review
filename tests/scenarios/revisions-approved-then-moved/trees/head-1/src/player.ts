import { formatDuration } from "./format";

export function trackLabel(title: string, seconds: number): string {
  return `${title} (${formatDuration(seconds)})`;
}
