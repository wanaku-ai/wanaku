import {
  Button,
  DataTable,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableHeader,
  TableRow,
  TableToolbar,
  TableToolbarContent,
  Tag,
} from '@carbon/react';
import { Add, Edit, TrashCan, View } from '@carbon/icons-react';
import React from 'react';
import type { CredentialBinding } from '../../models';
import { TableEmptyState } from '../EmptyTableState';
import { formatMechanism } from './bindings';

interface BindingsTableProps {
  bindings: CredentialBinding[];
  onAdd: () => void;
  onViewDetails: (binding: CredentialBinding) => void;
  onEdit: (binding: CredentialBinding) => void;
  onDelete: (binding: CredentialBinding) => void;
}

const headers = [
  { key: 'id', header: 'ID' },
  { key: 'forwardId', header: 'Forward' },
  { key: 'origin', header: 'Origin' },
  { key: 'mechanism', header: 'Mechanism' },
  { key: 'allowedPurposes', header: 'Allowed Purposes' },
  { key: 'secretRefs', header: 'Secret Refs' },
  { key: 'revision', header: 'Revision' },
];

export const BindingsTable: React.FC<BindingsTableProps> = ({
  bindings,
  onAdd,
  onViewDetails,
  onEdit,
  onDelete,
}) => {
  const bindingsById = new Map(bindings.map((binding) => [binding.id, binding]));

  const rows = bindings.map((binding) => ({
    id: binding.id,
    forwardId: binding.forwardId,
    origin: binding.origin,
    mechanism: formatMechanism(binding.mechanism),
    allowedPurposes: (binding.allowedPurposes ?? []).join(', '),
    secretRefs: (binding.secretRefs ?? []).join(', '),
    revision: binding.revision ?? '—',
  }));

  return (
    <div data-testid="bindings-table">
      <DataTable rows={rows} headers={headers}>
        {({
          rows: tableRows,
          headers: tableHeaders,
          getToolbarProps,
          getTableProps,
          getHeaderProps,
          getRowProps,
        }) => (
          <TableContainer>
            <TableToolbar {...getToolbarProps()}>
              <TableToolbarContent>
                <Button renderIcon={Add} onClick={onAdd}>
                  Add Binding
                </Button>
              </TableToolbarContent>
            </TableToolbar>
            <Table {...getTableProps()} aria-label="Credential bindings">
              <TableHead>
                <TableRow>
                  {tableHeaders.map((header) => (
                    <TableHeader {...getHeaderProps({ header })} key={header.key}>
                      {header.header}
                    </TableHeader>
                  ))}
                  <TableHeader>Actions</TableHeader>
                </TableRow>
              </TableHead>
              <TableBody>
                {tableRows.map((row) => {
                  const binding = bindingsById.get(row.id);
                  if (!binding) return null;
                  return (
                    <TableRow {...getRowProps({ row })} key={row.id}>
                      {row.cells.map((cell) => {
                        if (cell.info.header === 'allowedPurposes') {
                          return (
                            <TableCell key={cell.id}>
                              {(binding.allowedPurposes ?? []).map((purpose, index) => (
                                <Tag key={`${purpose}-${index}`} type="blue" size="sm">
                                  {purpose}
                                </Tag>
                              ))}
                            </TableCell>
                          );
                        }
                        if (cell.info.header === 'secretRefs') {
                          return (
                            <TableCell key={cell.id}>
                              {(binding.secretRefs ?? []).map((ref, index) => (
                                <Tag key={`${ref}-${index}`} type="gray" size="sm">
                                  {ref}
                                </Tag>
                              ))}
                            </TableCell>
                          );
                        }
                        return <TableCell key={cell.id}>{cell.value}</TableCell>;
                      })}
                      <TableCell>
                        <Button
                          hasIconOnly
                          kind="ghost"
                          renderIcon={View}
                          iconDescription={`View binding ${binding.id}`}
                          onClick={() => onViewDetails(binding)}
                        />
                        <Button
                          hasIconOnly
                          kind="ghost"
                          renderIcon={Edit}
                          iconDescription={`Edit binding ${binding.id}`}
                          onClick={() => onEdit(binding)}
                        />
                        <Button
                          hasIconOnly
                          kind="ghost"
                          renderIcon={TrashCan}
                          iconDescription={`Delete binding ${binding.id}`}
                          onClick={() => onDelete(binding)}
                        />
                      </TableCell>
                    </TableRow>
                  );
                })}
                {bindings.length === 0 && (
                  <TableEmptyState
                    colSpan={headers.length + 1}
                    title="No credential bindings"
                    body="Click Add Binding to connect a forward to its credentials."
                  />
                )}
              </TableBody>
            </Table>
          </TableContainer>
        )}
      </DataTable>
    </div>
  );
};
