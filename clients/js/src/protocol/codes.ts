/**
 * The error codes, as section 8 of `docs/client-implementors/sql-protocol.md` lists them.
 */

export const codes = {
  // 1xx: the connection.
  Malformed: 100,
  Version: 101,
  Unexpected: 102,
  Number: 103,
  NoTransaction: 104,
  NoSuch: 105,

  // 2xx: access.
  LoginFailed: 200,
  NotAllowed: 201,
  NoDatabase: 202,
  DatabaseExists: 203,
  NoProfile: 204,
  BadName: 205,
  LastAdministrator: 206,
  WindowTooShort: 207,
  SnapshotsTooClose: 208,

  // 3xx: the statement.
  Parse: 300,
  Unsupported: 301,
  Invalid: 302,
  Type: 303,
  Evaluation: 304,
  NoTable: 310,
  TableExists: 311,
  NoIndex: 312,
  IndexExists: 313,
  NoColumn: 314,
  DuplicateColumn: 315,
  NoCollation: 316,
  NoSchema: 317,
  NoFunction: 318,
  Ambiguous: 319,
  NoValue: 320,
  UnusedValue: 321,
  NotNull: 330,
  Duplicate: 331,
  DuplicateRows: 332,
  RowTooLong: 333,
  BuildWithRows: 334,
  LastVersion: 335,
  LeaseInDoubt: 336,
  BadDefinition: 337,
  BadUpload: 338,
  ValueTooLong: 339,
  UploadExpired: 340,
  Reclaimed: 341,

  // 4xx: the commit.
  Conflict: 400,
  UniqueViolation: 401,
  CommitRefused: 402,
  InDoubt: 403,
  CommitFailed: 404,
  StatementFailed: 405,
  Expired: 406,

  // 5xx: limits.
  Cancelled: 500,
  TimedOut: 501,
  TooMuchMemory: 502,
  ResultTooLong: 503,
  Closing: 504,
  TooManyTransactions: 505,
  TooManyRequests: 506,
  TooManyConnections: 507,
  Idle: 508,
  TooManyUploads: 509,
  UploadTooLong: 510,
  TooFarAhead: 511,

  // 6xx: the server.
  Unavailable: 600,
  Internal: 601,
} as const;

/** A code's name, as `DbError.code` gives it. */
export type CodeName = keyof typeof codes;

const names = new Map<number, string>(Object.entries(codes).map(([name, code]) => [code, name]));

/** The name of the code `code`, or the number as text for a code the library does not know. */
export function codeName(code: number): string {
  return names.get(code) ?? String(code);
}
