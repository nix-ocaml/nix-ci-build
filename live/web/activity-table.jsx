import { Status } from "./controls.jsx";
import { useState } from "react";
import { Button, Table } from "@radix-ui/themes";
import { ArrowDown, ArrowUp, ArrowUpDown } from "lucide-react";
import {
  createPaginatedRowModel,
  createSortedRowModel,
  rowPaginationFeature,
  rowSortingFeature,
  sortFn_basic,
  sortFn_text,
  tableFeatures,
  useTable,
} from "@tanstack/react-table";
import { KINDS, duration } from "./model.js";

const features = tableFeatures({
  rowPaginationFeature,
  rowSortingFeature,
  paginatedRowModel: createPaginatedRowModel(),
  sortedRowModel: createSortedRowModel(),
  sortFns: { text: sortFn_text, basic: sortFn_basic },
});

const columns = [
  { accessorKey: "name", header: "Activity / package", sortFn: "text" },
  { accessorKey: "kind", header: "Type", sortFn: "text" },
  { accessorKey: "state", header: "Status", sortFn: "text" },
  { accessorKey: "seconds", header: "Observed duration", sortFn: "basic" },
  { accessorKey: "phase", header: "Phase", sortFn: "text" },
];
const pageSize = 30;

export default function ActivityTable({ rows, select }) {
  const [sorting, setSorting] = useState([]);
  const [page, setPage] = useState(0);
  // Keep the current page through live refreshes. Filters can shorten it.
  const pages = Math.ceil(rows.length / pageSize);
  const pageIndex = Math.max(0, Math.min(page, pages - 1));
  const table = useTable({
    features,
    columns,
    data: rows,
    getRowId: (row) => row.id,
    state: { sorting, pagination: { pageIndex, pageSize } },
    onSortingChange: (next) => {
      setSorting(next);
      setPage(0);
    },
    autoResetPageIndex: false,
  });
  if (!rows.length)
    return <p className="inline-empty">No activities match this query.</p>;
  return (
    <div className="activity-table">
      <Table.Root aria-label="Package activities" size="1" layout="fixed">
        <Table.Header>
          <Table.Row>
            {table.getAllColumns().map((column) => {
              const sorted = column.getIsSorted();
              const Arrow =
                sorted === "desc"
                  ? ArrowDown
                  : sorted === "asc"
                    ? ArrowUp
                    : ArrowUpDown;
              return (
                <Table.ColumnHeaderCell
                  key={column.id}
                  aria-sort={
                    sorted
                      ? sorted === "desc"
                        ? "descending"
                        : "ascending"
                      : "none"
                  }
                >
                  <button type="button" onClick={() => column.toggleSorting()}>
                    {column.columnDef.header}
                    <Arrow size={12} />
                  </button>
                </Table.ColumnHeaderCell>
              );
            })}
          </Table.Row>
        </Table.Header>
        <Table.Body>
          {table.getRowModel().rows.map(({ id, original: row }) => (
            <Table.Row
              key={id}
              align="center"
              onClick={() => select(row.nodeId, row.id)}
            >
              <Table.Cell>
                <button type="button" className="table-activity-name">
                  <strong>{row.name}</strong>
                  {row.drvPath && <code>{row.drvPath}</code>}
                </button>
              </Table.Cell>
              <Table.Cell>{KINDS[row.kind] || row.kind}</Table.Cell>
              <Table.Cell>
                <Status state={{ status: row.state }} />
              </Table.Cell>
              <Table.Cell>
                <code>{duration(row.seconds)}</code>
              </Table.Cell>
              <Table.Cell>{row.phase || "—"}</Table.Cell>
            </Table.Row>
          ))}
        </Table.Body>
      </Table.Root>
      {pages > 1 && (
        <div className="activity-pages">
          <Button
            size="1"
            color="gray"
            variant="surface"
            disabled={!pageIndex}
            onClick={() => setPage(pageIndex - 1)}
          >
            Previous
          </Button>
          <span>
            Page {pageIndex + 1} of {pages}
          </span>
          <Button
            size="1"
            color="gray"
            variant="surface"
            disabled={pageIndex + 1 === pages}
            onClick={() => setPage(pageIndex + 1)}
          >
            Next
          </Button>
        </div>
      )}
    </div>
  );
}
