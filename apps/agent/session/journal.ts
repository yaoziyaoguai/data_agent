import { SessionManager, type FileEntry } from '@earendil-works/pi-coding-agent';
import { constants, mkdirSync, lstatSync, fstatSync, chmodSync, fchmodSync, openSync, closeSync, readFileSync, writeFileSync, fsyncSync, linkSync, unlinkSync, existsSync, type Stats } from 'node:fs';
import { basename, dirname, join, resolve } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { fileURLToPath } from 'node:url';
import { randomUUID } from 'node:crypto';

const directory=resolve(fileURLToPath(new URL('../../../.local/pi-sessions/',import.meta.url)));
const entryTypes=new Set(['message','model_change','thinking_level_change','usage','compaction','custom','custom_message','branch_summary','label','session_info','context_edit']);
// 记录已完成权限校验与目录项 fsync 的日志路径及其 inode；若文件被删除重建或权限被改宽则重新加固并 fsync 目录。
const syncedJournalInodes = new Map<string, number>();
// 按活跃 SessionManager 复用只读 fd 执行 fsync，规避 macOS 每次 append 后重新 openSync 触发的系统文件扫描开销；
// 仍保留 lstat/fstat 的符号链接、inode、0600 权限校验与真实 fsyncSync，并在 deliver 结束或上限淘汰时及时关闭。
type JournalHandle = { path: string; fd: number; dev: number; ino: number; closed: boolean };
const MAX_OPEN_JOURNAL_HANDLES = 64;
const sessionHandles = new WeakMap<SessionManager, JournalHandle>();
const openHandles = new Set<JournalHandle>();
const handleRegistry = new FinalizationRegistry<JournalHandle>((handle) => {
  if (handle.closed) return;
  handle.closed = true;
  openHandles.delete(handle);
  closeSync(handle.fd);
});

function closeHandle(handle: JournalHandle) {
  if (handle.closed) return;
  handle.closed = true;
  openHandles.delete(handle);
  handleRegistry.unregister(handle);
  closeSync(handle.fd);
}

export function closeSessionJournal(manager: SessionManager) {
  const handle = sessionHandles.get(manager);
  if (!handle) return;
  sessionHandles.delete(manager);
  closeHandle(handle);
}

function privateDirectory() {
  try {
    const stat = lstatSync(directory);
    if (stat.isDirectory() && !stat.isSymbolicLink() && (stat.mode & 0o777) === 0o700) return directory;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
  }
  mkdirSync(directory,{recursive:true,mode:0o700});
  const stat=lstatSync(directory);
  if(!stat.isDirectory()||stat.isSymbolicLink())throw new Error('checkpoint_storage_invalid');
  chmodSync(directory,0o700);return directory;
}
function sessionPath(file:string) {
  if(!/^[A-Za-z0-9_-]{1,128}\.jsonl$/.test(file))throw new Error('checkpoint_storage_invalid');
  return join(privateDirectory(),file);
}
export function validateEntries(entries:unknown[],sessionId?:string,leaf?:string|null):FileEntry[] {
  const header=entries[0] as Record<string,unknown>|undefined;
  if(!header||header.type!=='session'||header.version!==3||typeof header.id!=='string'||!/^[A-Za-z0-9_-]{1,64}$/.test(header.id)||(sessionId!==undefined&&header.id!==sessionId))throw new Error('checkpoint_storage_invalid');
  const seen=new Set<string>([header.id]);
  for(const entry of entries.slice(1)) {
    if(!entry||typeof entry!=='object')throw new Error('checkpoint_storage_invalid');
    const value=entry as Record<string,unknown>;
    if(typeof value.type!=='string'||!entryTypes.has(value.type)||typeof value.id!=='string'||seen.has(value.id)||(value.parentId!==null&&(typeof value.parentId!=='string'||value.parentId===header.id||!seen.has(value.parentId))))throw new Error('checkpoint_storage_invalid');
    seen.add(value.id);
  }
  if(leaf!==undefined&&leaf!==null&&(!seen.has(leaf)||leaf===header.id))throw new Error('checkpoint_leaf_unavailable');
  return entries as FileEntry[];
}
function openJournal(cwd:string,file:string,sessionId:string,leaf:string|null) {
  const path=sessionPath(file);
  if(!existsSync(path))throw new Error('checkpoint_storage_missing');
  const stat=lstatSync(path);
  if(!stat.isFile()||stat.isSymbolicLink())throw new Error('checkpoint_storage_invalid');
  const fd=openSync(path,constants.O_RDONLY|constants.O_NOFOLLOW);
  let lineCount = 0;
  try {
    const text=new TextDecoder('utf-8',{fatal:true}).decode(readFileSync(fd));
    if(!text.endsWith('\n'))throw new Error('checkpoint_storage_invalid');
    const firstNewline = text.indexOf('\n');
    // SDK 会跳过坏行并升级旧头部；先锁定持久格式，再核对它实际加载的条目数。
    validateEntries([JSON.parse(text.slice(0, firstNewline))],sessionId);
    for (let pos = firstNewline; pos !== -1; pos = text.indexOf('\n', pos + 1)) lineCount++;
  }catch(error){
    if(error instanceof SyntaxError||error instanceof TypeError)throw new Error('checkpoint_storage_invalid');
    throw error;
  }finally{closeSync(fd);}
  const manager=SessionManager.open(path,dirname(path),cwd);
  const entries=[manager.getHeader(),...manager.getEntries()];
  if(entries.length!==lineCount)throw new Error('checkpoint_storage_invalid');
  const verified=validateEntries(entries,sessionId,leaf);
  if(leaf===null)manager.resetLeaf();else manager.branch(leaf);
  return {manager,entries:verified};
}
function syncDirectoryEntry(path: string, ino: number) {
  const root = openSync(dirname(path), constants.O_RDONLY);
  try { fsyncSync(root); } finally { closeSync(root); }
  if (syncedJournalInodes.size >= 256) syncedJournalInodes.clear();
  syncedJournalInodes.set(path, ino);
}
function syncJournal(path:string, syncDirectory = false) {
  const fd=openSync(path,constants.O_RDONLY|constants.O_NOFOLLOW);
  let stat: ReturnType<typeof fstatSync>;
  let needsDirSync = syncDirectory;
  try {
    stat = fstatSync(fd);
    const modeChanged = (stat.mode & 0o777) !== 0o600;
    const inodeChanged = syncedJournalInodes.get(path) !== stat.ino;
    needsDirSync = syncDirectory || modeChanged || inodeChanged;
    if (modeChanged) fchmodSync(fd, 0o600);
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
  if (needsDirSync) syncDirectoryEntry(path, stat.ino);
}
function syncSessionJournal(manager: SessionManager, path: string, pathStat: Stats) {
  const existing = sessionHandles.get(manager);
  if (existing && !existing.closed && existing.path === path && existing.dev === pathStat.dev && existing.ino === pathStat.ino) {
    openHandles.delete(existing);
    openHandles.add(existing);
    const fdStat = fstatSync(existing.fd);
    const modeChanged = (fdStat.mode & 0o777) !== 0o600;
    const inodeChanged = syncedJournalInodes.get(path) !== fdStat.ino;
    if (modeChanged) fchmodSync(existing.fd, 0o600);
    fsyncSync(existing.fd);
    if (modeChanged || inodeChanged) syncDirectoryEntry(path, fdStat.ino);
    return;
  }
  if (existing) {
    sessionHandles.delete(manager);
    closeHandle(existing);
  }
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  let fdStat: ReturnType<typeof fstatSync>;
  try {
    fdStat = fstatSync(fd);
    if (!fdStat.isFile()) throw new Error('checkpoint_storage_invalid');
    const modeChanged = (fdStat.mode & 0o777) !== 0o600;
    const inodeChanged = syncedJournalInodes.get(path) !== fdStat.ino;
    if (modeChanged) fchmodSync(fd, 0o600);
    fsyncSync(fd);
    if (modeChanged || inodeChanged) syncDirectoryEntry(path, fdStat.ino);
  } catch (error) {
    closeSync(fd);
    throw error;
  }
  if (openHandles.size >= MAX_OPEN_JOURNAL_HANDLES) {
    const oldest = openHandles.values().next().value;
    if (oldest) closeHandle(oldest);
  }
  const handle: JournalHandle = { path, fd, dev: fdStat.dev, ino: fdStat.ino, closed: false };
  openHandles.add(handle);
  handleRegistry.register(manager, handle, handle);
  sessionHandles.set(manager, handle);
}
export function createStoredSession(cwd:string) {
  return SessionManager.create(cwd,privateDirectory());
}
export function openStoredSession(cwd:string,file:string,sessionId:string,leaf:string|null) {
  return openJournal(cwd,file,sessionId,leaf).manager;
}
export function importStoredSession(cwd:string,entries:unknown[],leaf:string|null) {
  const valid=validateEntries(entries,undefined,leaf);
  const sessionId=String(valid[0].id),file=sessionId+'.jsonl',path=sessionPath(file);
  if(!existsSync(path)) {
    const temporary=path+'.'+randomUUID();
    try {
      writeFileSync(temporary,valid.map(entry=>JSON.stringify(entry)).join('\n')+'\n',{flag:'wx',mode:0o600});
      syncJournal(temporary, true);
      try{linkSync(temporary,path);}catch(error){if((error as NodeJS.ErrnoException).code!=='EEXIST')throw error;}
    }finally{if(existsSync(temporary))unlinkSync(temporary);}
  }
  const {manager,entries:existing}=openJournal(cwd,file,sessionId,leaf);
  const byId=new Map(existing.map(entry=>[entry.id,entry]));
  if(valid.some(entry=>!isDeepStrictEqual(byId.get(entry.id),entry)))throw new Error('checkpoint_conflict');
  syncJournal(path, true);
  return manager;
}
export function storedReference(manager:SessionManager,verifyPersisted=false) {
  const file=manager.getSessionFile();
  if(!manager.isPersisted()||!file)return null;
  if(dirname(file)!==privateDirectory())throw new Error('checkpoint_storage_invalid');
  let pathStat: Stats;
  try {
    pathStat = lstatSync(file);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
    // Pi尚无user/assistant时不会创建文件；此时只导出很小的初始化状态。
    if(manager.getEntries().some(entry=>entry.type==='message'&&['user','assistant'].includes(entry.message.role)))throw new Error('checkpoint_storage_missing');
    return null;
  }
  if (!pathStat.isFile() || pathStat.isSymbolicLink()) throw new Error('checkpoint_storage_invalid');
  // 正常运行由SDK同步追加；异常出口才核内存leaf是否实际落盘。
  if(verifyPersisted)openJournal(manager.getCwd(),basename(file),manager.getSessionId(),manager.getLeafId());
  syncSessionJournal(manager, file, pathStat);
  return {kind:'pi_session' as const,file:basename(file),session_id:manager.getSessionId()};
}
