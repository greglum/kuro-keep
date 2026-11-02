/**
 * One table for every list. Wide screens get a normal table; under 40rem each row becomes a card
 * whose cells carry their column name (`data-label`), so a phone never scrolls sideways.
 */
import type { ComponentChildren } from 'preact';

export interface Column<T> {
  label: string;
  /** Defaults to the label; set it when labels can repeat (SQL result columns). */
  key?: string;
  cell: (row: T) => ComponentChildren;
  /** The cell that names the row: a row header, and the card's title on narrow screens. */
  head?: boolean;
  /** Actions: no label on narrow screens. */
  actions?: boolean;
  /** Hide the column header text visually (it stays for screen readers). */
  hiddenLabel?: boolean;
  /** Free text that may break anywhere (operator-chosen names). Other values keep whole tokens. */
  wrap?: boolean;
}

export function DataTable<T>({
  label,
  rows,
  columns,
  rowKey,
}: {
  label: string;
  rows: T[];
  columns: Column<T>[];
  rowKey: (row: T, index: number) => string;
}) {
  return (
    <div class="table-wrap" role="region" aria-label={label} tabIndex={0}>
      <table class="dtable">
        <thead>
          <tr>
            {columns.map((c) => (
              <th scope="col" key={c.key ?? c.label}>
                {c.hiddenLabel ? <span class="visually-hidden">{c.label}</span> : c.label}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, i) => (
            <tr key={rowKey(row, i)}>
              {columns.map((c) =>
                c.head ? (
                  <th scope="row" key={c.key ?? c.label} class="cell-head">
                    {c.cell(row)}
                  </th>
                ) : (
                  <td
                    key={c.key ?? c.label}
                    data-label={c.actions || c.hiddenLabel ? undefined : c.label}
                    class={c.actions ? 'cell-actions' : undefined}
                  >
                    {/* One wrapper, so on narrow screens the value is a single grid item beside its label. */}
                    <span class={c.wrap ? 'cell-value cell-wrap' : 'cell-value'}>{c.cell(row)}</span>
                  </td>
                ),
              )}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
