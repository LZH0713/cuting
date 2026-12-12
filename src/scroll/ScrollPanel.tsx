import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { call, isWindows } from '../lib/ipc';

/**
 * Live state of the scroll capture, pushed by Rust on every stitch and pulled
 * once on mount (a session may have started before this page loaded).
 */
interface Progress {
  widthPx: number;
  heightPx: number;
  frames: number;
  preview: string;
}

/** Sessions end with a null progress event; anything running is then moot. */
function applyProgress(
  payload: Progress | null,
  setProgress: (p: Progress | null) => void,
  setBusyBoth: (b: boolean) => void,
  setError: (e: string | null) => void,
) {
  setProgress(payload);
  // A new session (or the previous one ending) always lifts a stuck busy
  // flag: the buttons must never stay dead across sessions.
  setBusyBoth(false);
  if (payload === null) setError(null);
}

/**
 * Tall floating sidebar for a long screenshot. Scrolling stays with the app
 * under the cursor (the outline window is mouse-transparent and this sidebar
 * parks beside the region). The preview shows the full stitched width and
 * automatically follows the bottom as new rows arrive; scrolling up pauses
 * auto-follow so the user can inspect earlier content.
 */
export function ScrollPanel() {
  const [progress, setProgress] = useState<Progress | null>(null);
  const [busy, setBusy] = useState(false);
  const [busyLabel, setBusyLabel] = useState('正在处理…');
  const [error, setError] = useState<string | null>(null);
  const [showJumpBottom, setShowJumpBottom] = useState(false);

  const busyRef = useRef(false);
  const previewWrapRef = useRef<HTMLDivElement>(null);
  const followBottomRef = useRef(true);
  const programmaticScrollRef = useRef(false);

  const setBusyBoth = (next: boolean) => {
    busyRef.current = next;
    setBusy(next);
  };

  const scrollToBottom = (smooth = false) => {
    const el = previewWrapRef.current;
    if (!el) return;
    programmaticScrollRef.current = true;
    if (smooth) {
      el.scrollTo({ top: el.scrollHeight, behavior: 'smooth' });
    } else {
      el.scrollTop = el.scrollHeight;
    }
    requestAnimationFrame(() => {
      programmaticScrollRef.current = false;
    });
  };

  const syncAutoFollow = () => {
    if (followBottomRef.current) scrollToBottom(false);
  };

  const onPreviewScroll = () => {
    if (programmaticScrollRef.current) return;
    const el = previewWrapRef.current;
    if (!el) return;
    const gap = el.scrollHeight - el.scrollTop - el.clientHeight;
    const atBottom = gap <= 24;
    followBottomRef.current = atBottom;
    setShowJumpBottom(!atBottom && el.scrollHeight > el.clientHeight + 32);
  };

  useLayoutEffect(() => {
    if (progress === null) {
      followBottomRef.current = true;
      setShowJumpBottom(false);
    } else {
      syncAutoFollow();
    }
  }, [progress]);

  useEffect(() => {
    let disposed = false;
    const unlistens: UnlistenFn[] = [];
    call<Progress | null>('scroll_state')
      .then((p) => {
        if (!disposed) applyProgress(p, setProgress, setBusyBoth, setError);
      })
      .catch(() => {});
    listen<Progress | null>('scroll-progress', (e) => {
      if (!disposed) applyProgress(e.payload, setProgress, setBusyBoth, setError);
    }).then((un) => unlistens.push(un));
    return () => {
      disposed = true;
      unlistens.forEach((un) => un());
    };
  }, []);

  const save = () => {
    if (busyRef.current || !progress) return;
    setBusyLabel('正在保存…');
    setBusyBoth(true);
    setError(null);
    call('scroll_capture_save').catch((e) => {
      setError(e instanceof Error ? e.message : String(e));
      setBusyBoth(false);
    });
    // 成功时 Rust 在编码完成后才收起面板（编码大图要几秒），busy 由下一个
    // 会话的首个事件或本会话的收尾事件复位。
  };

  const copy = () => {
    if (busyRef.current || !progress) return;
    setBusyLabel('正在复制…');
    setBusyBoth(true);
    setError(null);
    call('scroll_capture_copy')
      .catch((e) => setError(e instanceof Error ? e.message : String(e)))
      .finally(() => setBusyBoth(false));
  };

  const pin = () => {
    if (busyRef.current || !progress) return;
    setBusyLabel('正在贴图…');
    setBusyBoth(true);
    setError(null);
    call('scroll_capture_pin')
      .catch((e) => setError(e instanceof Error ? e.message : String(e)))
      .finally(() => setBusyBoth(false));
  };

  const cancel = () => {
    if (busyRef.current) return;
    setBusyBoth(true);
    call('scroll_capture_cancel', { reason: 'panel' }).catch(() => setBusyBoth(false));
  };

  const keyRef = useRef<(e: KeyboardEvent) => void>(() => {});
  keyRef.current = (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      copy();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      cancel();
    } else if ((e.metaKey || e.ctrlKey) && (e.key === 's' || e.key === 'S')) {
      e.preventDefault();
      save();
    } else if (!e.metaKey && !e.ctrlKey && !e.altKey && (e.key === 'p' || e.key === 'P')) {
      e.preventDefault();
      pin();
    }
  };

  useEffect(() => {
    const handler = (e: KeyboardEvent) => keyRef.current(e);
    window.addEventListener('keydown', handler);
    return () => window.removeEventListener('keydown', handler);
  }, []);

  const startDrag = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    void call('scroll_panel_start_drag').catch(() => {});
  };

  return (
    <div className="scroll-panel">
      <div className="scroll-header" onPointerDown={startDrag} title="按住拖动面板位置">
        <div className="scroll-title-row">
          <span className="scroll-dot" aria-hidden="true" />
          <span className="title">长截图</span>
          <span className="grow" />
          {progress ? (
            <span className="scroll-meta">
              <b>{Math.round(progress.widthPx)} × {Math.round(progress.heightPx)}</b> · {progress.frames} 帧
            </span>
          ) : (
            <span className="scroll-meta">正在准备…</span>
          )}
        </div>
        {error ? (
          <div className="status scroll-error">{error}</div>
        ) : (
          <div className="status">{busy ? busyLabel : '向下滚动目标页面，预览实时拼接'}</div>
        )}
      </div>

      <div className="scroll-preview-stage">
        <div ref={previewWrapRef} className="scroll-preview" onScroll={onPreviewScroll}>
          {progress?.preview ? (
            <img src={progress.preview} alt="长截图预览" onLoad={syncAutoFollow} draggable={false} />
          ) : (
            <div className="scroll-preview-empty">等待首帧…</div>
          )}
        </div>
        {showJumpBottom && (
          <button
            type="button"
            className="scroll-jump-btn"
            onClick={() => {
              followBottomRef.current = true;
              setShowJumpBottom(false);
              scrollToBottom(true);
            }}
          >
            ↓ 追随底部
          </button>
        )}
      </div>

      <div className="actions">
        {/* 复制是最高频动作：放最前、主色、Enter 直达 */}
        <button className="primary" onClick={copy} disabled={!progress || busy}>
          复制 (Enter)
        </button>
        <button onClick={pin} disabled={!progress || busy}>
          贴图 (P)
        </button>
        <button onClick={save} disabled={!progress || busy}>
          {isWindows() ? '保存 (Ctrl+S)' : '保存 (⌘S)'}
        </button>
        <button onClick={cancel} disabled={busy}>
          取消 (Esc)
        </button>
      </div>
    </div>
  );
}
