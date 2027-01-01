import { Button, InlineNotification, SkeletonText } from '@carbon/react';
import { useRef, type ReactNode } from 'react';
import type { LoadState } from '../../hooks/load-state';

interface DetailSectionProps<T> {
  id: string;
  title: string;
  state: LoadState<T>;
  onRetry: () => void;
  /** Content that stays visible in every state, for example a filter. */
  controls?: ReactNode;
  children: (data: T) => ReactNode;
}

/** A page section that shows its own loading, error, and loaded states. */
export const DetailSection = <T,>({
  id,
  title,
  state,
  onRetry,
  controls,
  children,
}: DetailSectionProps<T>) => {
  const heading = useRef<HTMLHeadingElement>(null);

  const retry = () => {
    // The Retry button disappears, so keep the keyboard focus in this section.
    heading.current?.focus();
    onRetry();
  };

  return (
    <section
      className="evaluator-detail__section"
      aria-labelledby={`${id}-heading`}
      aria-busy={state.status === 'loading'}
    >
      <h2 id={`${id}-heading`} ref={heading} tabIndex={-1}>
        {title}
      </h2>
      {controls}
      {state.status === 'loading' && (
        <div role="status">
          <span className="cds--visually-hidden">Loading {title.toLowerCase()}</span>
          <SkeletonText paragraph lineCount={3} width="60%" />
        </div>
      )}
      {state.status === 'error' && (
        <>
          <InlineNotification
            kind="error"
            role="alert"
            title={`${title} could not be loaded`}
            subtitle={state.message}
            lowContrast
            hideCloseButton
          />
          <Button kind="tertiary" size="md" onClick={retry}>
            Retry
          </Button>
        </>
      )}
      {state.status === 'success' && children(state.data)}
    </section>
  );
};
