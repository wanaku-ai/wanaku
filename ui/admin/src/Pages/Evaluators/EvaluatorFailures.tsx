import {
  Link,
  Pagination,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableHeader,
  TableRow,
  Tile,
} from '@carbon/react';
import { Link as RouterLink } from 'react-router-dom';
import type { AuditPage } from '../../hooks/api/use-audit';
import { auditEventPath } from '../../router/links.models';
import { formatAuditDate } from '../Audit/audit-utils';
import { guidanceFor } from './evaluator-detail';

interface EvaluatorFailuresProps {
  page: AuditPage;
  activeRevision?: number;
  onPageChange: (offset: number) => void;
}

export const EvaluatorFailures = ({
  page,
  activeRevision,
  onPageChange,
}: EvaluatorFailuresProps) => {
  const { events, limit, offset, total } = page;
  if (total === 0) return <Tile>No failures are retained for this time range.</Tile>;

  const revisionLabel = (revision?: string | null) => {
    if (!revision) return '—';
    return Number(revision) === activeRevision ? `${revision} (active)` : revision;
  };

  return (
    <>
      <TableContainer>
        <Table aria-label="Evaluator failures">
          <TableHead>
            <TableRow>
              <TableHeader>Time</TableHeader>
              <TableHeader>Reason code</TableHeader>
              <TableHeader>What to check</TableHeader>
              <TableHeader>Effect</TableHeader>
              <TableHeader>Target</TableHeader>
              <TableHeader>Revision</TableHeader>
              <TableHeader>Evidence</TableHeader>
            </TableRow>
          </TableHead>
          <TableBody>
            {events.map((event) => {
              const time = formatAuditDate(event.timestamp);
              return (
                <TableRow key={event.event_id}>
                  <TableCell>{time}</TableCell>
                  <TableCell>{event.reason_code}</TableCell>
                  <TableCell>{guidanceFor(event.reason_code)}</TableCell>
                  <TableCell>
                    {event.decision === 'block' ? 'Request blocked' : 'Request allowed'}
                  </TableCell>
                  <TableCell>{event.target ?? '—'}</TableCell>
                  <TableCell>{revisionLabel(event.policy_revision)}</TableCell>
                  <TableCell>
                    <Link
                      as={RouterLink}
                      to={auditEventPath(event.event_id)}
                      aria-label={`View evidence for ${event.reason_code} at ${time}`}
                    >
                      View evidence
                    </Link>
                  </TableCell>
                </TableRow>
              );
            })}
          </TableBody>
        </Table>
      </TableContainer>
      <Pagination
        page={Math.floor(offset / limit) + 1}
        pageSize={limit}
        pageSizes={[limit]}
        pageSizeInputDisabled
        totalItems={total}
        onChange={({ page: next }) => onPageChange((next - 1) * limit)}
      />
    </>
  );
};
