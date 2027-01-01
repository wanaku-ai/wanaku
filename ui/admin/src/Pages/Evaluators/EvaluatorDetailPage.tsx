import {
  Breadcrumb,
  BreadcrumbItem,
  Button,
  InlineNotification,
  Link,
  Select,
  SelectItem,
  Tile,
} from '@carbon/react';
import { Renew } from '@carbon/icons-react';
import { useCallback, useState } from 'react';
import { Link as RouterLink, useParams } from 'react-router-dom';
import { RevisionDetails } from '../../components/RevisionDetails';
import { useAudit } from '../../hooks/api/use-audit';
import { getActiveRevision } from '../../hooks/api/use-evaluators';
import { useMetrics } from '../../hooks/api/use-metrics';
import { useLoadState } from '../../hooks/load-state';
import { ExternalLinks, Links } from '../../router/links.models';
import { formatAuditDate } from '../Audit/audit-utils';
import { DetailSection } from './DetailSection';
import { EvaluatorDefinition } from './EvaluatorDefinition';
import { EvaluatorFailures } from './EvaluatorFailures';
import { EvaluatorMetrics } from './EvaluatorMetrics';
import { FAILURE_RANGES, rangeStart } from './evaluator-detail';
import './EvaluatorDetailPage.scss';

const FAILURES_PER_PAGE = 10;

const EvaluatorDetailPage = () => {
  const { name = '' } = useParams();
  const { getMetrics } = useMetrics();
  const { listEvents } = useAudit();
  const [failureQuery, setFailureQuery] = useState({ range: '24h', offset: 0 });

  const loadMetrics = useCallback(async () => {
    const { data } = await getMetrics();
    return {
      since: data.collected_since,
      // A name can equal an inherited property name, so read only the entries of the map.
      evaluator: new Map(Object.entries(data.evaluators)).get(name),
    };
  }, [getMetrics, name]);

  const loadFailures = useCallback(async () => {
    const { data } = await listEvents({
      evaluator: name,
      failure: true,
      from: rangeStart(failureQuery.range, Date.now()),
      limit: FAILURES_PER_PAGE,
      offset: failureQuery.offset,
    });
    return data;
  }, [failureQuery, listEvents, name]);

  const { state: revisionState, reload: reloadRevision } = useLoadState(getActiveRevision);
  const { state: metricsState, reload: reloadMetrics } = useLoadState(loadMetrics);
  const { state: failuresState, reload: reloadFailures } = useLoadState(loadFailures);

  const active =
    revisionState.status === 'success' && revisionState.data.state === 'active'
      ? revisionState.data.revision
      : undefined;
  const evaluator = active?.evaluators.find((entry) => entry.name === name);

  const refresh = () => {
    void Promise.all([reloadRevision(), reloadMetrics(), reloadFailures()]);
  };

  return (
    <div className="evaluator-detail">
      <Breadcrumb noTrailingSlash className="evaluator-detail__breadcrumb">
        <BreadcrumbItem>
          <Link as={RouterLink} to={Links.Evaluators}>
            Evaluators
          </Link>
        </BreadcrumbItem>
        <BreadcrumbItem isCurrentPage>{name}</BreadcrumbItem>
      </Breadcrumb>
      <div className="evaluator-detail__heading">
        <div>
          <h1 className="title">{name}</h1>
          <p className="description">Configuration, metrics, and failures of this evaluator.</p>
        </div>
        <Button kind="ghost" renderIcon={Renew} onClick={refresh}>
          Refresh
        </Button>
      </div>

      <DetailSection
        id="definition"
        title="Definition"
        state={revisionState}
        onRetry={() => void reloadRevision()}
      >
        {() =>
          evaluator ? (
            <EvaluatorDefinition evaluator={evaluator} />
          ) : (
            <InlineNotification
              kind="warning"
              title="Evaluator not found"
              subtitle="The active revision does not contain this evaluator. Metrics and failures on this page come from an earlier definition."
              lowContrast
              hideCloseButton
            />
          )
        }
      </DetailSection>

      <DetailSection
        id="active-revision"
        title="Active revision"
        state={revisionState}
        onRetry={() => void reloadRevision()}
      >
        {() =>
          active ? (
            <>
              <p>
                Revision <strong>{active.revision.id}</strong>
              </p>
              <RevisionDetails revision={active.revision} />
            </>
          ) : (
            <Tile>No evaluator revision is currently active.</Tile>
          )
        }
      </DetailSection>

      <DetailSection
        id="metrics"
        title="Metrics"
        state={metricsState}
        onRetry={() => void reloadMetrics()}
      >
        {({ since, evaluator: metrics }) => (
          <>
            <p>
              Time range: since server start ({formatAuditDate(since)}), across all revisions of
              this evaluator name.
            </p>
            {metrics ? (
              <EvaluatorMetrics metrics={metrics} engine={evaluator?.engine} />
            ) : (
              <Tile>This evaluator has not run since the server started.</Tile>
            )}
          </>
        )}
      </DetailSection>

      <DetailSection
        id="failures"
        title="Recent failures"
        state={failuresState}
        onRetry={() => void reloadFailures()}
        controls={
          <>
            <p>
              The audit trail keeps a limited number of events and can outlive a restart. The number
              of failures here can differ from the metrics.
            </p>
            <Select
              id="failure-range"
              labelText="Time range"
              value={failureQuery.range}
              onChange={(event) => setFailureQuery({ range: event.target.value, offset: 0 })}
            >
              {FAILURE_RANGES.map(({ id, label }) => (
                <SelectItem key={id} value={id} text={label} />
              ))}
            </Select>
          </>
        }
      >
        {(page) => (
          <EvaluatorFailures
            page={page}
            activeRevision={active?.revision.id}
            onPageChange={(offset) => setFailureQuery(({ range }) => ({ range, offset }))}
          />
        )}
      </DetailSection>

      <section className="evaluator-detail__section" aria-labelledby="troubleshooting-heading">
        <h2 id="troubleshooting-heading">Troubleshooting</h2>
        <ul>
          <li>
            <strong>The evaluator does not run:</strong> compare the trigger method and namespace
            with the request. Only the first matching evaluator in the list runs.
          </li>
          <li>
            <strong>Requests are blocked without a policy reason:</strong> look for failures above.
            With on_failure set to deny, a failure blocks the request.
          </li>
          <li>
            <strong>LLM errors, empty results, or schema retries increase:</strong> check the LLM
            connection, and make the prompt more explicit.
          </li>
          <li>
            <strong>WASM failures increase:</strong> check the processor limits, and build the
            module again.
          </li>
        </ul>
        <Link href={ExternalLinks.EvaluatorTroubleshooting} target="_blank" rel="noreferrer">
          Read the evaluator troubleshooting guide (opens in a new tab)
        </Link>
      </section>
    </div>
  );
};

export const Component = EvaluatorDetailPage;
