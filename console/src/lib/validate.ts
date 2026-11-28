/**
 * Shared client-side validation rules aligned with backend `crates/kernel/src/id.rs`
 * and `crates/resources/src/routing/mod.rs`.
 */

/** Matches `kernel::id::is_valid_id`: lowercase letter, then 1 to 39 lowercase letters, digits, or `-`. */
export const VALID_ID = /^[a-z][a-z0-9-]{1,39}$/;

export const ID_RULE_TEXT = 'ID must be 2 to 40 characters: start with a lowercase letter and use only a-z, 0-9, or -.';

export const MAX_ROUTE_TARGETS = 10;
export const MAX_ROUTE_WEIGHT = 1000;

export function hasControlChar(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f) return true;
  }
  return false;
}
