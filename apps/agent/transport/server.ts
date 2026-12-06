import { createServer } from 'node:http';
import type { RunEnvelope, CancelRun } from '../../../packages/contracts/generated/boundary.ts';
import type { deliver, DeliveryStage } from '../session/deliver.ts';

// 只放行同源契约可解释的分类；超时/限流/重试耗尽/用量未知/取消等原义不被吞并成unexpected。
const ALLOWED_FAILURE_CODES = new Set([
  'model_unavailable', 'model_secret_unavailable', 'model_credential_required',
  'provider_configuration_invalid', 'provider_model_unavailable', 'model_capacity_invalid',
  'invalid_skill_resource', 'invalid_skill_receipt', 'model_run_failed',
  'model_request_failed', 'model_input_limit', 'model_output_limit',
  'request_too_large: model_input_limit', 'model_budget_exhausted',
  'model_timeout', 'model_auth_failed', 'model_rate_limited', 'model_quota_exhausted',
  'model_service_unavailable', 'model_network_error', 'model_retry_exhausted',
  'model_usage_unknown', 'model_usage_invalid', 'model_limits_exceeded',
  'model_finalize_unconfirmed', 'model_receipt_unknown', 'provider_transport_rejected',
  'provider_parameters_changed', 'provider_payload_invalid',
  'run_cancelled', 'stale_context', 'checkpoint_conflict', 'budget_exhausted',
  'answer_sources_required', 'no_final_output', 'invalid_tool_arguments', 'unavailable',
]);

function failureCode(error: unknown): string {
  if (!(error instanceof Error)) return 'unexpected_error';
  const code = (error as Error & {code?: unknown}).code;
  if (typeof code === 'string' && ALLOWED_FAILURE_CODES.has(code)) return code;
  return ALLOWED_FAILURE_CODES.has(error.message) ? error.message : 'unexpected_error';
}

// 延后加载契约校验器与 HTTP 客户端依赖，避免阻塞 Bridge HTTP 监听与 /health 就绪；首个业务请求直接复用同一次预热 Promise。
type TransportDeps = {
  decodeContract: typeof import('../../../packages/contracts/validate.ts').decodeContract;
  rustRequestFailure: typeof import('./client.ts').rustRequestFailure;
};
let transportDepsPromise: Promise<TransportDeps> | undefined;
export function loadTransportDeps(): Promise<TransportDeps> {
  return (transportDepsPromise ??= Promise.all([
    import('../../../packages/contracts/validate.ts'),
    import('./client.ts'),
  ]).then(([{ decodeContract }, { rustRequestFailure }]) => ({ decodeContract, rustRequestFailure })));
}

export function createDeliveryServer(
  apiUrl: string,
  token: string,
  dispatch: typeof deliver,
  fault = '',
  options?: { isHealthy?: () => boolean; onHealthOk?: () => void },
) {
  const active=new Map<string,{run:RunEnvelope,controller:AbortController}>();
  let draining=false;
  const server=createServer(async(request,response)=>{
    let deliveryStage: DeliveryStage | 'delivery' = 'delivery';
    if(draining&&request.url!=='/cancel-run'){
      // 409 沿用桥接未接纳的合同，Worker 归还本次交付尝试；先同步设置状态码再排空请求体以避免 TCP RST。
      response.statusCode=request.url==='/health'?503:409;
      response.setHeader('connection','close');
      let drained=0;
      try{for await(const chunk of request){drained+=Buffer.isBuffer(chunk)?chunk.length:Buffer.byteLength(chunk);if(drained>512*1024)break;}}catch{}
      response.end();return;
    }
    if(request.url==='/health'&&request.method==='GET'){
      if(options?.isHealthy&&!options.isHealthy()){response.writeHead(503,{'connection':'close'}).end('unhealthy');return;}
      if(options?.onHealthOk)response.once('finish',options.onHealthOk);
      response.end('ok');return;
    }
    if(request.headers.authorization!=='Bearer '+token){console.error('bridge_auth_rejected');response.writeHead(401).end();return;}
    if(request.method!=='POST'||!['/resume-and-deliver','/cancel-run'].includes(request.url??'')){response.writeHead(404).end();return;}
    let run:RunEnvelope|undefined;let acquired=false;
    let deps: TransportDeps | undefined;
    try{
      const chunks:Buffer[]=[];let receivedBytes=0;
      for await(const chunk of request){const bytes=Buffer.isBuffer(chunk)?chunk:Buffer.from(chunk);receivedBytes+=bytes.length;if(receivedBytes>512*1024)throw new Error('payload too large');chunks.push(bytes);}
      deps=await loadTransportDeps();
      const text=Buffer.concat(chunks,receivedBytes).toString('utf8');
      if(request.url==='/cancel-run'){
        const input=deps.decodeContract<CancelRun>('CancelRun',JSON.parse(text));
        const entry=[...active.values()].find(e=>e.run.run_id===input.run_id&&e.run.lease_epoch===input.lease_epoch);
        entry?.controller.abort();
        if(draining)response.setHeader('connection','close');
        response.writeHead(200).end('cancel_notified');return;
      }
      run=deps.decodeContract<RunEnvelope>('RunEnvelope',JSON.parse(text));
      if(active.has(run.conversation_id)){response.writeHead(409).end();return;}
      const controller=new AbortController();active.set(run.conversation_id,{run,controller});acquired=true;
      await dispatch(run,apiUrl,token,fault,controller.signal,stage=>{deliveryStage=stage;});
      if(draining)response.setHeader('connection','close');
      response.writeHead(200).end('finished');
    }catch(error){
      const code=failureCode(error),host=deps?.rustRequestFailure(error);
      const errorKind=error instanceof Error&&['Error','TypeError','SyntaxError','TimeoutError','AbortError'].includes(error.name)?error.name:'other';
      console.error(JSON.stringify({event:'bridge_failed',run_id:run?.run_id??'invalid',
        message_id:run?.message_id??null,recovery_chain_id:run?.recovery_chain_id??null,
        stage:host?.path==='/internal/finish'?'finish':host?'host_request':deliveryStage,
        call_site:host?.path??'deliver.'+deliveryStage,
        code,error_kind:errorKind,path:host?.path??null,http_status:host?.status??null,
        elapsed_ms:host?.elapsedMs??null,reason:host?.reason??(code==='unexpected_error'?'other':code)}));
      // 失败码随响应体返回，worker据此区分确定性配置失败与可重试中断。
      if(draining)response.setHeader('connection','close');
      response.writeHead(500,{'content-type':'application/json'}).end(JSON.stringify({code}));}
    finally{if(acquired&&run)active.delete(run.conversation_id);}
  });
  server.keepAliveTimeout=95_000;
  server.headersTimeout=100_000;
  return Object.assign(server,{drain(){
    draining=true;
    // 已锁定的 Node 在关闭监听时会一并关闭空闲 HTTP 连接。
    server.close();
  }});
}
