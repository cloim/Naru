import { t, useLocale } from './i18n.js';
import React, {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  lazy,
  Suspense,
} from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Link, useNavigate, useParams } from 'react-router-dom';
import {
  Box,
  Layers,
  HardDrive,
  Network,
  Settings2,
  Activity,
  Camera,
  Play,
  Square,
  RotateCw,
  Trash2,
  Download,
  Plus,
  Search,
  ChevronRight,
  Terminal,
  FileCode,
  Menu,
  X,
  Copy,
  ArrowUpRight,
  Pause,
  RefreshCw,
  CircleHelp,
  Check,
  LoaderCircle,
  Container,
  ShipWheel,
  Tag,
} from 'lucide-react';
import { Button, Badge, Skeleton, ErrorState, useData, jobNames, stateNames } from './ui.jsx';
import { cn, tw } from './tw.js';
import { Modal } from './components/Modal/Modal.jsx';
export function FormDialog({ value, close, busy }) {
  useLocale();
  const [values, setValues] = useState(
      Object.fromEntries(value.fields.map((f) => [f.key, f.value || ''])),
    ),
    [error, setError] = useState(''),
    [pending, setPending] = useState(false);
  busy = busy || pending;
  // 작업(job)은 접수되면 스스로 창을 닫는다. 그 밖의 동작은 true를 돌려주면 닫고, 예외를 던지면 이유를 보여 준다.
  const submit = async (e) => {
    e.preventDefault();
    if (busy) return;
    setError('');
    setPending(true);
    try {
      if ((await value.onSubmit(values)) === true) close();
    } catch (e) {
      setError(e.message);
    } finally {
      setPending(false);
    }
  };
  return (
    <Modal
      isOpen
      onClose={() => !busy && close()}
      closeOnEscape={!busy}
      closeOnOverlayClick={!busy}
      title={value.title}
      size={value.fields.some((f) => f.type === 'textarea') ? 'lg' : 'md'}
      storageKey="form-dialog"
      footer={
        <>
          <Button disabled={busy} onClick={close}>
            {' '}
            {t('취소')}{' '}
          </Button>
          <Button primary disabled={busy} type="submit" form="action-form">
            {value.readOnly ? t('닫기') : busy ? t('접수 중…') : t('실행')}
          </Button>
        </>
      }
    >
      <form id="action-form" onSubmit={submit}>
        {value.description && <p className="mb-4.5 text-[13px] text-muted">{value.description}</p>}
        {value.fields.map((f) => (
          <label className={tw.field} key={f.key}>
            <span>{f.label}</span>
            {f.type === 'textarea' ? (
              <textarea
                readOnly={value.readOnly}
                rows={f.rows || 6}
                required={f.required}
                value={values[f.key]}
                placeholder={f.placeholder}
                onChange={(e) => setValues({ ...values, [f.key]: e.target.value })}
              />
            ) : (
              <input
                autoComplete="off"
                type={f.type || 'text'}
                required={f.required}
                pattern={f.pattern}
                value={values[f.key]}
                placeholder={f.placeholder}
                onChange={(e) => setValues({ ...values, [f.key]: e.target.value })}
              />
            )}{' '}
            {f.hint && <small>{f.hint}</small>}
          </label>
        ))}
        {error && (
          <p role="alert" className="text-[12px] whitespace-pre-wrap text-[#ad413a]">
            {error}
          </p>
        )}
      </form>
    </Modal>
  );
}

export function JobDialog({ id, close }) {
  useLocale();
  const data = useData('job:' + id, '/jobs/' + id, {
    refetchInterval: (q) =>
      ['queued', 'running'].includes(q.state.data?.job?.state || 'queued') ? 1000 : false,
  });
  const logRef = useRef(null),
    follow = useRef(true);
  // 새 로그를 따라가되, 사용자가 위로 올려 읽는 동안에는 그 자리를 지킨다.
  useEffect(() => {
    if (follow.current && logRef.current) logRef.current.scrollTop = logRef.current.scrollHeight;
  }, [data.data?.log]);
  return (
    <Modal
      isOpen
      onClose={close}
      title={t(jobNames[data.data?.job.type]) || t('작업 진행')}
      size="lg"
      storageKey="job-log"
      resizable
      footer={
        <>
          <span className="mr-auto" aria-live="polite">
            {data.data && (
              <Badge
                state={data.data.job.state}
                tone={data.data.job.state === 'running' ? 'wait' : undefined}
              >
                {t(stateNames[data.data.job.state])}
              </Badge>
            )}
          </span>
          <Button onClick={close}>{t('닫기')}</Button>
        </>
      }
    >
      {data.error ? (
        <ErrorState error={data.error} retry={() => data.refetch()} />
      ) : (
        <>
          {data.data?.logTruncated && (
            <p className="mb-2 text-[12px] text-muted">
              {t('로그가 길어 마지막 부분만 표시합니다. 전체 로그는 데이터 폴더의 jobs 폴더에 있습니다.')}
            </p>
          )}
          <pre
            ref={logRef}
            tabIndex={0}
            aria-label={t('작업 로그')}
            onScroll={(event) => {
              const el = event.currentTarget;
              follow.current = el.scrollHeight - el.scrollTop - el.clientHeight < 30;
            }}
            className={cn(tw.terminal, 'h-[410px] max-h-none min-h-[220px] max-tablet:h-[50vh]')}
          >
            {data.data?.log || t('작업을 접수했습니다. 준비 중…')}
          </pre>
        </>
      )}
    </Modal>
  );
}
