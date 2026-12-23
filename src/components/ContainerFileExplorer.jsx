import { t, useLocale } from '../i18n.js';
import React, { useEffect, useMemo, useState } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import {
  Folder,
  FileText,
  CornerLeftUp,
  Search,
  X,
  Trash2,
  Edit,
  Download,
  Upload,
  RefreshCw,
  Save,
} from 'lucide-react';
import {
  useActions,
  useData,
  Button,
  IconButton,
  CopyButton,
  Skeleton,
  ErrorState,
  bytes,
} from '../ui.jsx';
import { Modal } from './Modal/Modal.jsx';
import { api, downloadFile, downloadVolume, uploadFile } from '../api.js';
import { cn, tw } from '../tw.js';

// 서버가 파일 하나를 메모리에 담아 옮기는 한도(files.rs의 FILE_LIMIT)와 같다.
const FILE_LIMIT = 100 * 1024 * 1024;

export function ResourceFileExplorer({
  containerId,
  targetType: propTargetType,
  targetId: propTargetId,
}) {
  useLocale();
  const targetType = propTargetType || 'containers';
  const targetId = propTargetId || containerId;
  const isVolume = targetType === 'volumes';
  const { notify, confirm, status } = useActions();
  const qc = useQueryClient();
  const [currentPath, setCurrentPath] = useState('/');
  const [search, setSearch] = useState('');
  useEffect(() => setSearch(''), [currentPath]);
  const [editFile, setEditFile] = useState(null);
  const [editContent, setEditContent] = useState('');
  const [saving, setSaving] = useState(false);
  const [transferring, setTransferring] = useState(false);
  const edited = !!editFile && editContent !== editFile.text;

  const filesRoute = `/${targetType}/${encodeURIComponent(targetId)}/files`;
  const queryKey = `${filesRoute}:${currentPath}`;
  const files = useData(queryKey, `${filesRoute}?path=${encodeURIComponent(currentPath)}`, {
    enabled: !!targetId && !(isVolume && status?.managed === false),
  });

  // 장치나 소켓은 파일처럼 읽을 수 없고, 볼륨 안의 링크는 볼륨 밖을 가리킬 수 있어 서버가 열지 않는다.
  const readable = (entry) => entry.mode[0] === '-' || (!!entry.link && !isVolume);
  const openable = (entry) => (entry.link && isVolume ? false : entry.isDir || readable(entry));

  const pathParts = useMemo(() => {
    const parts = currentPath.split('/').filter(Boolean);
    const crumbs = [{ name: '/', path: '/' }];
    let acc = '';
    for (const part of parts) {
      acc += '/' + part;
      crumbs.push({ name: part, path: acc });
    }
    return crumbs;
  }, [currentPath]);

  const entries = useMemo(() => {
    const list = files.data?.entries || [];
    if (!search.trim()) return list;
    const q = search.toLowerCase();
    return list.filter((e) => e.name.toLowerCase().includes(q));
  }, [files.data?.entries, search]);

  const goUp = () => {
    if (currentPath === '/') return;
    const parts = currentPath.split('/').filter(Boolean);
    parts.pop();
    setCurrentPath('/' + parts.join('/'));
  };

  const openFile = async (entry) => {
    try {
      const res = await api(`${filesRoute}/content?path=${encodeURIComponent(entry.path)}`);
      setEditFile({ ...entry, text: res.text });
      setEditContent(res.text);
    } catch (e) {
      notify(e);
    }
  };

  const saveFile = async () => {
    if (!editFile) return;
    setSaving(true);
    try {
      await api(`${filesRoute}/content`, {
        method: 'PUT',
        body: { path: editFile.path, text: editContent },
      });
      qc.invalidateQueries({ queryKey: [queryKey] });
      notify(t('파일을 저장했습니다.'));
      setEditFile(null);
    } catch (e) {
      notify(e);
    } finally {
      setSaving(false);
    }
  };

  const deleteEntry = (entry) => {
    confirm(
      t('파일 삭제'),
      t('{0}을(를) 삭제합니다. 되돌릴 수 없습니다.', [entry.name]),
      async () => {
        await api(`${filesRoute}?path=${encodeURIComponent(entry.path)}`, { method: 'DELETE' });
        qc.invalidateQueries({ queryKey: [queryKey] });
        return true;
      },
    );
  };

  const upload = async (file) => {
    const targetPath = (currentPath === '/' ? '' : currentPath) + '/' + file.name;
    setTransferring(true);
    try {
      await uploadFile(`${filesRoute}/raw?path=${encodeURIComponent(targetPath)}`, file);
      qc.invalidateQueries({ queryKey: [queryKey] });
    } finally {
      setTransferring(false);
    }
    return true;
  };

  const handleFileUpload = (e) => {
    const file = e.target.files?.[0];
    e.target.value = '';
    if (!file) return;
    if (file.size > FILE_LIMIT) {
      notify(new Error(t('파일은 하나에 {0}까지 올릴 수 있습니다.', [bytes(FILE_LIMIT)])));
      return;
    }
    if (files.data?.entries?.some((entry) => entry.name === file.name)) {
      confirm(
        t('파일 덮어쓰기'),
        t('{0} 파일이 이미 있습니다. 새 파일로 덮어씁니다.', [file.name]),
        () => upload(file),
      );
      return;
    }
    upload(file).catch(notify);
  };

  const handleArchiveRestore = (e) => {
    const file = e.target.files?.[0];
    e.target.value = '';
    if (!file) return;
    confirm(
      t('볼륨 데이터 복원'),
      t('{0} 아카이브로 볼륨 데이터를 덮어씁니다. 계속하시겠습니까?', [file.name]),
      async () => {
        await uploadFile(`/volumes/${encodeURIComponent(targetId)}/import`, file, 'POST');
        qc.invalidateQueries({ queryKey: [queryKey] });
        notify(t('볼륨 데이터를 성공적으로 복원했습니다.'));
        return true;
      },
    );
  };

  const download = async (entry) => {
    setTransferring(true);
    try {
      await downloadFile(`${filesRoute}/raw?path=${encodeURIComponent(entry.path)}`, entry.name);
    } catch (e) {
      notify(e);
    } finally {
      setTransferring(false);
    }
  };

  if (isVolume && status?.managed === false)
    return <p className={tw.groupText}>{t('볼륨 파일 탐색과 아카이브는 로컬 WSL 전용입니다.')}</p>;
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {/* 탐색기 상단 툴바 */}
      <div className="flex flex-wrap items-center justify-between gap-2.5 border-b border-line bg-[#fbfcf9] px-4 py-2.5">
        <div className="flex min-w-0 flex-1 items-center gap-1.5 font-mono text-[12px]">
          <button
            type="button"
            disabled={currentPath === '/'}
            className="inline-flex h-8 w-8 items-center justify-center rounded-[6px] border border-[#dce2d9] bg-white text-[#738177] hover:border-[#bdcdbb] hover:text-brand disabled:opacity-40"
            onClick={goUp}
            title={t('상위 디렉터리로 이동')}
            aria-label={t('상위 디렉터리로 이동')}
          >
            <CornerLeftUp size={16} />
          </button>
          <div className="flex min-w-0 flex-wrap items-center gap-1 rounded-[6px] border border-[#e3e8df] bg-white px-2.5 py-1 text-ink">
            {pathParts.map((p, idx) => (
              <React.Fragment key={p.path}>
                {idx > 0 && <span className="text-[#9aa297]">/</span>}
                <button
                  type="button"
                  className={cn(
                    'hover:text-brand hover:underline',
                    idx === pathParts.length - 1 && 'font-semibold text-brand',
                  )}
                  onClick={() => setCurrentPath(p.path)}
                >
                  {p.name}
                </button>
              </React.Fragment>
            ))}
          </div>
        </div>

        <div className="flex items-center gap-2">
          <div className="flex h-8.5 w-44 items-center gap-1.5 rounded-[6px] border border-[#e3e8df] bg-white px-2 text-[#8c978e]">
            <Search size={14} />
            <input
              className="h-full min-w-0 flex-1 bg-transparent text-[11px] text-ink outline-0 placeholder:text-[#9aa29b]"
              placeholder={t('파일 검색')}
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
            {search && (
              <button type="button" onClick={() => setSearch('')}>
                <X size={13} />
              </button>
            )}
          </div>
          {isVolume && (
            <>
              <Button
                compact
                icon={Download}
                onClick={() => downloadVolume(targetId).catch(notify)}
                title={t('볼륨 전체 데이터를 TAR.GZ로 압축 다운로드')}
              >
                {t('백업')}
              </Button>
              <label
                className="inline-flex h-8.5 cursor-pointer items-center gap-1.5 rounded-[6px] border border-[#dce2d9] bg-white px-2.5 text-[12px] font-semibold text-ink hover:border-[#bdcdbb] hover:bg-[#f2f6ed]"
                title={t('TAR.GZ 아카이브로 볼륨 복원')}
              >
                <Upload size={14} />
                <span>{t('복원')}</span>
                <input
                  type="file"
                  accept=".tar,.tar.gz,.tgz"
                  className="hidden"
                  onChange={handleArchiveRestore}
                />
              </label>
            </>
          )}
          <label className="inline-flex h-8.5 cursor-pointer items-center gap-1.5 rounded-[6px] border border-[#dce2d9] bg-white px-2.5 text-[12px] font-semibold text-ink hover:border-[#bdcdbb] hover:bg-[#f2f6ed]">
            <Upload size={14} />
            <span>{transferring ? t('전송 중…') : t('파일 업로드')}</span>
            <input
              type="file"
              className="hidden"
              disabled={transferring}
              onChange={handleFileUpload}
            />
          </label>
          <Button
            compact
            icon={RefreshCw}
            disabled={files.isFetching}
            onClick={() => files.refetch()}
          >
            {t('새로고침')}
          </Button>
        </div>
      </div>

      {/* 파일 목록 */}
      <div className="min-h-0 flex-1 overflow-y-auto p-2">
        {files.isLoading ? (
          <Skeleton />
        ) : files.error ? (
          <ErrorState error={files.error} retry={() => files.refetch()} />
        ) : entries.length === 0 ? (
          <div className="p-12 text-center text-[13px] text-[#8c978e]">
            {t('디렉터리가 비어 있거나 일치하는 파일이 없습니다.')}
          </div>
        ) : (
          <div className="flex flex-col gap-0.5">
            {entries.map((entry) => (
              <div
                key={entry.path}
                className="flex items-center gap-3 rounded-[6px] px-3 py-2 text-[12px] transition-colors hover:bg-[#f2f6ed]"
              >
                {entry.isDir ? (
                  <Folder size={17} className="flex-none text-[#5b8a5d]" />
                ) : (
                  <FileText size={17} className="flex-none text-[#7a857c]" />
                )}
                <button
                  type="button"
                  className="flex min-w-0 flex-1 items-center justify-between gap-2 text-left"
                  disabled={!openable(entry)}
                  title={
                    entry.link && isVolume ? t('볼륨 안의 링크는 열 수 없습니다') : undefined
                  }
                  onClick={() => (entry.isDir ? setCurrentPath(entry.path) : openFile(entry))}
                >
                  <span
                    className={cn(
                      'truncate font-mono',
                      entry.isDir ? 'font-semibold text-brand hover:underline' : 'text-ink',
                    )}
                  >
                    {entry.name}
                    {entry.link && (
                      <span className="font-normal text-[#8c978e]"> → {entry.link}</span>
                    )}
                  </span>
                  <span className="flex flex-none items-center gap-4 text-[#8c978e]">
                    <span className="font-mono text-[11px]">{entry.mode}</span>
                    <span className="w-16 text-right font-mono text-[11px]">
                      {entry.isDir || entry.link ? '-' : bytes(entry.size)}
                    </span>
                  </span>
                </button>

                <div className="flex flex-none items-center gap-1">
                  {!entry.isDir && readable(entry) && (
                    <>
                      <IconButton icon={Edit} label={t('편집')} onClick={() => openFile(entry)} />
                      <IconButton
                        icon={Download}
                        label={t('다운로드')}
                        disabled={transferring}
                        onClick={() => download(entry)}
                      />
                    </>
                  )}
                  <IconButton
                    icon={Trash2}
                    danger="row"
                    label={t('삭제')}
                    onClick={() => deleteEntry(entry)}
                  />
                </div>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* 파일 편집 모달 */}
      {editFile && (
        <Modal
          isOpen
          title={editFile.name}
          size="lg"
          closeOnOverlayClick={!edited}
          closeOnEscape={!edited}
          onClose={() => setEditFile(null)}
          footer={
            <>
              <CopyButton
                text={editContent}
                label={t('내용 복사')}
                className="mr-auto h-9 w-9 border border-[#dce2d9] bg-white"
              />
              <Button onClick={() => setEditFile(null)}>{t('닫기')}</Button>
              <Button primary icon={Save} disabled={saving} onClick={saveFile}>
                {saving ? t('저장 중…') : t('저장')}
              </Button>
            </>
          }
        >
          <div className="flex flex-col gap-2">
            <span className="font-mono text-[11px] text-[#8c978e]">{editFile.path}</span>
            <textarea
              className={cn(
                tw.terminal,
                'h-[420px] max-h-none overflow-auto font-mono text-[12px] leading-relaxed select-text',
              )}
              spellCheck={false}
              value={editContent}
              onChange={(e) => setEditContent(e.target.value)}
            />
          </div>
        </Modal>
      )}
    </div>
  );
}

export const ContainerFileExplorer = ({ containerId }) => (
  <ResourceFileExplorer targetType="containers" targetId={containerId} />
);
