// Sort and filters of the table data panel. The server applies them; see `browse_edit.rs`.
export const TABLE_FILTER_OPERATORS = ['equals', 'contains', 'greater_than', 'less_than', 'is_null', 'is_not_null'];

export function tableFilterNeedsValue(operator) {
  return !['is_null', 'is_not_null'].includes(operator);
}

export function tableFilterLabel(filter, operatorLabel) {
  return tableFilterNeedsValue(filter.operator) ? `${filter.column} ${operatorLabel} “${filter.value}”` : `${filter.column} ${operatorLabel}`;
}

// Clicking a header goes through ascending, descending and back to the table's own order.
export function nextTableSort(sort, column) {
  if (sort?.column !== column) return { column, descending: false };
  return sort.descending ? null : { column, descending: true };
}
