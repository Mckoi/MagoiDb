/**
 * `magoidb`: a client of `magoidb-server` for Node.js. `README.md` is its guide.
 */

export { connect, Connection, isLoopback } from './connection.js';
export type { ConnectOptions, ConnectionState, Limits } from './connection.js';
export { Transaction } from './transaction.js';
export type { BeginOptions, CommitOptions, QueryOptions, StatementOptions } from './transaction.js';
export { Query } from './result.js';
export type { Result, Row, RowMode, Value } from './result.js';
export type { BatchOptions, BatchResults, BatchStatement } from './batch.js';
export { Reference, Upload } from './large.js';
export type { UploadOptions, UploadSource } from './large.js';
export { Admin } from './admin.js';
export type { ProfileOptions } from './admin.js';
export type { RetryOptions } from './retry.js';
export { Integer, Real, integer, real } from './protocol/values.js';
export type { Integers } from './protocol/values.js';
export type {
  Column,
  ColumnType,
  DatabaseRetention,
  DatabaseSpace,
  GroupSpace,
  Params,
  ProfileInfo,
  Retention,
  RetentionChange,
  RetentionReport,
  Snapshots,
  SnapshotsKept,
  Space,
} from './protocol/messages.js';
export { codes } from './protocol/codes.js';
export type { CodeName } from './protocol/codes.js';
export {
  BatchError,
  CommitUnknownError,
  ConnectionError,
  DbError,
  IntegerRangeError,
  PoolTimeoutError,
  ProtocolError,
} from './errors.js';
