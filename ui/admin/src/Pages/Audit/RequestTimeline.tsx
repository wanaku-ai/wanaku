import { useEffect, useState } from 'react';
import { useAudit } from '../../hooks/api/use-audit';
import type { AuditEvent, AuditPage } from '../../models';
import { formatAuditDate } from './audit-utils';

const TIMELINE_LIMIT = 100;

const evidenceLabels = {
  policy_decision: 'Policy decision',
  enforcement_action: 'Enforcement action',
  matched_rules: 'Matched rules',
  evaluation_status: 'Evaluation status',
  content_kind: 'Inspected content',
  action: 'Integrity action',
  findings: 'Integrity findings',
  effective_action: 'Effective action',
  schema_retries: 'Schema retries',
  processor_outcome: 'Processor outcome',
  destination_kind: 'Destination type',
  error_category: 'Error category',
};

const TimelineEvent = ({ event }: { event: AuditEvent }) => (
  <li>
    <strong>{event.reason_code}</strong> · {event.decision} · {formatAuditDate(event.timestamp)}
    <dl className="audit-detail__grid">
      {[
        ['Stage', event.filter ?? event.category],
        ['Namespace', event.namespace],
        ['Target', event.target],
        ['Evaluator', event.evaluator],
        ['Destination ID', event.upstream_id],
        ['Duration (ms)', event.duration_ms],
        ...Object.entries(evidenceLabels).map(([key, label]) => [label, event.attributes[key]]),
      ].map(([label, value]) =>
        typeof label === 'string' && value != null ? (
          <div className="audit-detail__field" key={label}>
            <dt>{label}</dt>
            <dd>{typeof value === 'object' ? JSON.stringify(value) : String(value)}</dd>
          </div>
        ) : null,
      )}
    </dl>
  </li>
);

export const RequestTimeline = ({ correlationId }: { correlationId: string }) => {
  const { listEvents } = useAudit();
  const [timeline, setTimeline] = useState<AuditPage>();
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    const controller = new AbortController();
    listEvents(
      { correlation_id: correlationId, limit: TIMELINE_LIMIT },
      { signal: controller.signal },
    )
      .then(({ data }) => {
        if (!controller.signal.aborted) setTimeline(data);
      })
      .catch(() => {
        if (!controller.signal.aborted) setFailed(true);
      });
    return () => controller.abort();
  }, [correlationId, listEvents]);

  const events = timeline?.events
    .filter((event) => !event.source && event.attributes.execution_correlated === true)
    .sort((left, right) => left.sequence - right.sequence);

  return (
    <section className="audit-detail__section" aria-labelledby="audit-timeline-heading">
      <h3 id="audit-timeline-heading">Request timeline</h3>
      {failed && <p role="alert">Could not load the request timeline.</p>}
      {!failed && !timeline && <p role="status">Loading request timeline…</p>}
      {timeline && !events?.length && <p>No retained request evidence.</p>}
      {!!events?.length && (
        <ol className="audit-detail__timeline">
          {events.map((event) => (
            <TimelineEvent event={event} key={event.event_id} />
          ))}
        </ol>
      )}
      {timeline && timeline.total > timeline.events.length && (
        <p>
          Showing request evidence from the most recent {timeline.events.length} matching events.
        </p>
      )}
    </section>
  );
};
