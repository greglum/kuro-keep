/**
 * Whether a table region is a Tab stop (Table.tsx). Only a table wider than its region needs one,
 * so a keyboard user can scroll it; a table that fits adds no stop.
 */
export function regionTabIndex(scrollWidth: number, clientWidth: number): 0 | undefined {
  return scrollWidth > clientWidth ? 0 : undefined;
}
