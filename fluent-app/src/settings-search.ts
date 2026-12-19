export interface SettingSearchEntry {
  label: string;
  category: string;
  page: string;
  target: string;
  keywords: string;
}

function normalize(value: string): string {
  return value.trim().toLocaleLowerCase("zh-CN");
}

function relevance(entry: SettingSearchEntry, query: string): number | null {
  const label = normalize(entry.label);
  const category = normalize(entry.category);
  const keywords = normalize(entry.keywords).split(/\s+/u).filter(Boolean);

  if (label.startsWith(query)) return 0;
  if (keywords.includes(query)) return 50;

  const labelIndex = label.indexOf(query);
  if (labelIndex >= 0) return 100 + labelIndex;

  const categoryIndex = category.indexOf(query);
  if (categoryIndex >= 0) return 200 + categoryIndex;

  const keywordIndex = keywords.findIndex((keyword) => keyword.includes(query));
  if (keywordIndex >= 0) return 300 + keywordIndex;
  return null;
}

export function rankSettingSearchEntries(
  entries: readonly SettingSearchEntry[],
  rawQuery: string,
  limit = 7,
): SettingSearchEntry[] {
  const query = normalize(rawQuery);
  if (!query || limit <= 0) return [];

  return entries
    .map((entry, originalIndex) => ({
      entry,
      originalIndex,
      score: relevance(entry, query),
    }))
    .filter((match): match is typeof match & { score: number } => match.score !== null)
    .sort((left, right) => left.score - right.score || left.originalIndex - right.originalIndex)
    .slice(0, limit)
    .map(({ entry }) => entry);
}
