/**
 * The retry loop and its waits (section 7 of `docs/js-client-plan.md`): a transaction is run again
 * only where a failure has **retry** set.
 */

import { DbError } from './errors.js';

/** How many attempts a loop makes at most. */
export const ATTEMPTS = 10;

/** The bound of the first wait, in ms: it doubles with each attempt, up to `MOST_WAIT`. */
export const FIRST_WAIT = 2;
export const MOST_WAIT = 250;

/** What a loop is run with. */
export interface RetryOptions {
  /** How many attempts at most: 10 by default. */
  attempts?: number;
  /** Stops the loop between attempts: the last failure is thrown. */
  signal?: AbortSignal;
}

/** The bound of the wait after attempt `attempt`, counted from 1. */
export function bound(attempt: number, first = FIRST_WAIT, most = MOST_WAIT): number {
  return Math.min(most, first * 2 ** Math.min(30, Math.max(0, attempt - 1)));
}

/** Waits `ms`, or less if `signal` aborts. */
export function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal?.aborted) {
      resolve();
      return;
    }
    const done = () => {
      clearTimeout(timer);
      signal?.removeEventListener('abort', done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal?.addEventListener('abort', done, { once: true });
  });
}

/** Waits a random time up to the bound after attempt `attempt`. */
export function pause(attempt: number, signal?: AbortSignal, first = FIRST_WAIT, most = MOST_WAIT): Promise<void> {
  return sleep(Math.random() * bound(attempt, first, most), signal);
}

/** Whether a failure is worth another attempt: the server set **retry**. */
export function worthAnother(err: unknown): boolean {
  return err instanceof DbError && err.retry;
}
