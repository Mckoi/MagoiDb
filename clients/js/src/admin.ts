/**
 * The administrators' requests (section 10 of `docs/js-client-plan.md`). The server refuses them to
 * a profile that is no administrator's, `NotAllowed`; the library does not.
 */

import type { Connection } from './connection.js';
import * as messages from './protocol/messages.js';
import { ProtocolError } from './errors.js';
import type { ProfileInfo, RetentionChange, RetentionReport, Space } from './protocol/messages.js';

/** What a profile is made or changed with. */
export interface ProfileOptions {
  /** Its password: left out, a profile there is keeps its own. */
  password?: string;
  admin?: boolean;
  enabled?: boolean;
}

/** A connection's administrators' requests. */
export class Admin {
  readonly #conn: Connection;

  /** @internal */
  constructor(conn: Connection) {
    this.#conn = conn;
  }

  /** Makes a database, if there is none of the name. */
  async createDatabase(name: string): Promise<void> {
    await this.#conn._ask(null, messages.createDatabase(name), 'Ok');
  }

  /**
   * Makes a profile, or changes one there is: `admin` left out is false, and `enabled` true. Refused,
   * `LastAdministrator`, where it would leave no enabled administrator.
   */
  async putProfile(name: string, options: ProfileOptions = {}): Promise<void> {
    const frame = messages.putProfile(name, options.password, options.admin ?? false, options.enabled ?? true);
    await this.#conn._ask(null, frame, 'Ok');
  }

  /** Drops a profile. Refused, `LastAdministrator`, where it is the last enabled administrator. */
  async dropProfile(name: string): Promise<void> {
    await this.#conn._ask(null, messages.dropProfile(name), 'Ok');
  }

  async listProfiles(): Promise<ProfileInfo[]> {
    const answer = await this.#conn._ask(null, messages.listProfiles(), 'Profiles');
    return answer.kind === 'Profiles' ? answer.profiles : [];
  }

  /** Returns the server's most recently computed storage usage report. */
  async space(): Promise<Space> {
    const answer = await this.#conn._ask(null, messages.getSpace(), 'Space');
    if (answer.kind !== 'Space') {
      throw new ProtocolError(`no space in a ${answer.kind}`);
    }
    return answer.space;
  }

  /**
   * Returns each database's active retention policy. If `change` is provided, previews how many
   * versions would be kept and dropped without applying any changes.
   */
  async retention(change: RetentionChange = {}): Promise<RetentionReport> {
    return this.#retention(change, false);
  }

  /**
   * Updates version retention policies. Versions excluded by the new policy are dropped
   * permanently. Fails with `WindowTooShort` if the window is shorter than the uncommitted-data
   * protection window, or `SnapshotsTooClose` if snapshots are less than one hour apart.
   */
  async setRetention(change: RetentionChange): Promise<RetentionReport> {
    return this.#retention(change, true);
  }

  async #retention(change: RetentionChange, apply: boolean): Promise<RetentionReport> {
    const answer = await this.#conn._ask(null, messages.retention(change, apply), 'Retentions');
    if (answer.kind !== 'Retentions') {
      throw new ProtocolError(`no retention in a ${answer.kind}`);
    }
    return answer.report;
  }

  /** Asks the server to stop: a `Goodbye` follows once it does. */
  async stop(): Promise<void> {
    await this.#conn._ask(null, messages.stop(), 'Ok');
  }
}
