export type LibraryColumn =
  | "num"
  | "name"
  | "tag"
  | "artist"
  | "album"
  | "added"
  | "plays"
  | "time";

export interface QuerySort {
  field: string;
  asc: boolean;
}

/** Column headers can express any sort field in the query language. */
export const SORT_FIELD_BY_COLUMN: Record<LibraryColumn, string | null> = {
  num: null,
  name: "title",
  tag: "tags",
  artist: "artist",
  album: "album",
  added: "added_time",
  plays: "play_count",
  time: "duration",
};

/** Query-language sort fields that map back to a visible column. */
export const COLUMN_BY_SORT_FIELD: Record<string, LibraryColumn> = {
  title: "name",
  song_metadata: "name",
  tags: "tag",
  artist: "artist",
  album: "album",
  added_time: "added",
  play_count: "plays",
  duration: "time",
};
