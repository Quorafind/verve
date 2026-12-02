function formatBadge(tag: string, value: number): string {
  return `[${tag.toUpperCase()}] ${value.toFixed(1)}`;
}

module.exports = { formatBadge };
