import { create } from 'zustand';
import { gachaApi } from '../services/tauri-api';
import type { ResourcePackStatus } from '../types';

/*
 * 资源包状态的唯一来源。
 *
 * 原先只有在设置页才会轮询资源包状态，用户停在其它页面时完全看不到后台正在
 * 下载，"新角色没有头像"就很容易被误判成资源包发版有问题。这里把轮询上移到
 * 全局：应用启动后一直维护一份状态，设置页和悬浮指示器都读同一份数据，
 * 也避免两个页面各跑一套轮询把 get_resource_pack_status 打成双份。
 */

/** 下载中需要高频刷新，进度条才走得顺。 */
const POLL_ACTIVE_MS = 500;
/** 绝大多数时间资源包是装好且不变的，低频够用。 */
const POLL_IDLE_MS = 5000;

interface ResourcePackStore {
  status: ResourcePackStatus | null;
  /** 用户刚点了“检查更新/下载资源包”，后端返回前也算下载中。 */
  busy: boolean;
  startPolling: () => void;
  refresh: () => Promise<ResourcePackStatus | null>;
}

let timer: number | null = null;
let started = false;

function schedule(delay: number) {
  if (typeof window === 'undefined') return;
  if (timer !== null) window.clearTimeout(timer);
  timer = window.setTimeout(() => {
    timer = null;
    void poll();
  }, delay);
}

async function poll() {
  // 窗口不可见时不发请求，交给 visibilitychange 唤醒后立刻补一次。
  if (document.visibilityState === 'hidden') {
    schedule(POLL_IDLE_MS);
    return;
  }
  let downloading = useResourcePackStore.getState().busy;
  try {
    const status = await gachaApi.getResourcePackStatus();
    downloading = downloading || status.in_progress === true;
    useResourcePackStore.setState({ status });
  } catch {
    // 浏览器预览和应用退出时命令不可用，静默跳过这轮。
  }
  schedule(downloading ? POLL_ACTIVE_MS : POLL_IDLE_MS);
}

export const useResourcePackStore = create<ResourcePackStore>((set, get) => ({
  status: null,
  busy: false,

  startPolling: () => {
    if (started) return;
    started = true;
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState !== 'hidden') schedule(0);
    });
    void poll();
  },

  refresh: async () => {
    const current = get();
    if (current.busy || current.status?.in_progress) {
      return current.status;
    }
    set({ busy: true });
    // 立刻切到高频轮询，让进度条从按下的那一刻就开始动。
    schedule(0);
    try {
      const status = await gachaApi.refreshResourcePack();
      set({ status });
      return status;
    } finally {
      set({ busy: false });
      schedule(0);
    }
  },
}));
