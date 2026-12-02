/**
 * 客户端自更新：检查 → 下载 → 校验 → 交给安装程序。
 *
 * 与仓库内容无关，所以单独一个模块，不和 `flow.ts`（工作副本编排）混在一起。
 * 这里只处理「安装包」这一件事：
 *
 *   1. 服务端只告诉我们「有更新的版本 + releaseId + 哈希 + 大小」，没有下载 URL；
 *      内容走 gRPC 流式下发（见 `VcsClient.downloadClientRelease`），因此客户端
 *      不需要知道管理端的 HTTP 地址，也不需要额外开一个端口。
 *   2. 下载先写 `.part`，整份收完、哈希对上才改名成正式文件名——半截的文件
 *      绝不能被当成安装包打开。
 *   3. 校验用 blake3（与服务端 `content_hash` 同源），不一致就删掉重下。
 */
import * as fs from 'node:fs';
import * as path from 'node:path';

import { app } from 'electron';

import type { ClientReleaseDto, VcsClient } from './client';
import { hashFile } from './wc';

export type PlatformName = 'darwin' | 'windows' | 'linux';

/** Electron 的 `process.platform` 与服务端约定的三个平台名对齐。 */
export function hostPlatform(): PlatformName {
  if (process.platform === 'darwin') return 'darwin';
  if (process.platform === 'win32') return 'windows';
  return 'linux';
}

export interface UpdateCheck {
  currentVersion: string;
  platform: PlatformName;
  updateAvailable: boolean;
  latest: ClientReleaseDto | null;
}

export function currentVersion(): string {
  // 打包态来自 package.json 的 version；开发态同样是 0.1.0，与发布产物对齐。
  return app.getVersion();
}

export async function checkForUpdate(client: VcsClient): Promise<UpdateCheck> {
  const platform = hostPlatform();
  const version = currentVersion();
  const outcome = await client.checkClientUpdate(platform, version);
  return {
    currentVersion: version,
    platform,
    updateAvailable: outcome.updateAvailable && Boolean(outcome.latest),
    latest: outcome.latest,
  };
}

/** 安装包落盘目录：`<userData>/updates/`，与仓库工作副本完全分开。 */
export function updatesDir(): string {
  return path.join(app.getPath('userData'), 'updates');
}

/**
 * 下载并校验一份安装包，返回可直接交给系统打开的绝对路径。
 *
 * `onProgress` 会拿到「已收字节 / 总字节」，界面据此画进度条；总字节在服务端
 * 元数据里就有，所以第一片到达之前也能显示确定的总量。
 */
export async function downloadUpdate(
  client: VcsClient,
  release: ClientReleaseDto,
  onProgress?: (received: number, total: number) => void,
): Promise<{ path: string; bytes: number }> {
  const dir = updatesDir();
  fs.mkdirSync(dir, { recursive: true });
  // 文件名来自服务端，只取 basename，避免任何路径穿越。
  const name = path.basename(release.fileName || `svn-next-${release.version}`);
  const target = path.join(dir, name);
  const partial = `${target}.part`;

  let received = 0;
  try {
    received = await client.downloadClientRelease(release.releaseId, partial, (got, total) => {
      onProgress?.(got, total || release.sizeBytes);
    });
    if (release.sizeBytes > 0 && received !== release.sizeBytes) {
      throw new Error(
        `安装包下载不完整（${received} / ${release.sizeBytes} 字节），请重试`,
      );
    }
    if (release.contentHash) {
      const { hash } = await hashFile(partial);
      if (hash !== release.contentHash) {
        throw new Error('安装包校验失败（内容哈希不一致），请重新下载');
      }
    }
    // Windows 上 rename 到已存在的文件会失败（POSIX 会直接覆盖），先清掉旧的那份。
    if (fs.existsSync(target)) fs.unlinkSync(target);
    fs.renameSync(partial, target);
    return { path: target, bytes: received };
  } catch (err) {
    // 失败就清掉半截文件：留着一个 .part 只会让人以为「已经下好了」。
    try {
      fs.unlinkSync(partial);
    } catch {
      /* 文件可能根本没建出来 */
    }
    throw err;
  }
}
