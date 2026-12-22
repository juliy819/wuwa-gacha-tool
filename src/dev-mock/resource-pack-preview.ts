import { useEffect } from 'react';
import { useResourcePackStore } from '../store/useResourcePackStore';
import type { ResourcePackStatus } from '../types';

const FULL_TOTAL = 19_308_910;
const DELTA_TOTAL = 512_000;

/**
 * 开发环境预览资源包悬浮进度：?dev-resource-pack=1（整包）/ delta（增量）/ done（完成后）
 *
 * 悬浮提示只在真实后台下载时出现，浏览器预览里 Tauri 命令不可用，需要用这里
 * 注入一份假状态来检查尺寸、位置和文案。
 */
export function useDevMockResourcePackPreview(search: string): void {
  useEffect(() => {
    if (!import.meta.env.DEV) return;
    const mode = new URLSearchParams(search).get('dev-resource-pack');
    if (!mode) return;

    const planned = mode === 'delta' ? DELTA_TOTAL : FULL_TOTAL;
    let downloaded = mode === 'delta' ? 0 : Math.floor(planned * 0.18);
    const status = (inProgress: boolean): ResourcePackStatus => ({
      installed: true,
      version: '4.0',
      resource_count: 195,
      icon_count: 195,
      portrait_count: 67,
      last_error: null,
      in_progress: inProgress,
      phase: mode === 'delta' ? 'delta' : 'archive',
      downloaded,
      total: planned,
      proxy: 'gh-proxy.com',
      speed_bps: 320 * 1024,
      mode: mode === 'delta' ? 'delta' : 'archive',
      planned_total: planned,
    });
    const push = (inProgress: boolean) => useResourcePackStore.setState({ status: status(inProgress) });

    push(true);
    if (mode === 'done') {
      const finish = window.setTimeout(() => push(false), 1200);
      return () => window.clearTimeout(finish);
    }

    const timer = window.setInterval(() => {
      downloaded = Math.min(planned, downloaded + Math.round(planned * 0.06));
      if (downloaded >= planned) {
        window.clearInterval(timer);
        push(false);
        return;
      }
      push(true);
    }, 700);
    return () => window.clearInterval(timer);
  }, [search]);
}
