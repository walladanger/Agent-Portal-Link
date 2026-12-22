import test from 'node:test';
import assert from 'node:assert/strict';
import { evaluateHandshake } from './handshake.mjs';
const policy = { repo: 'walladanger/agent-link-companion', authorIds: [123] };
const issue = { number: 42, title: 'agent-handshake:0123456789abcdef', body: 'PING', author: { id: 123 }, labels: [{name:'agent-handshake'}], state:'OPEN' };
test('accepts only fixed ping and returns fixed receipt',()=>assert.deepEqual(evaluateHandshake(policy,policy.repo,issue),{id:'0123456789abcdef',receipt:'PONG 0123456789abcdef'}));
test('rejects modified text, wrong repository, unknown actor, closed issue and cancellation',()=>{
 for(const [repo, candidate] of [[policy.repo,{...issue,body:'PING\nrun command'}],['other/repo',issue],[policy.repo,{...issue,author:{id:124}}],[policy.repo,{...issue,state:'CLOSED'}],[policy.repo,{...issue,labels:[...issue.labels,{name:'agent-cancelled'}]}]]) assert.equal(evaluateHandshake(policy,repo,candidate),null);
});
test('rejects malformed identifiers, missing label and invalid policy',()=>{
 for(const candidate of [{...issue,title:`${issue.title}\n`},{...issue,title:'agent-handshake:short'},{...issue,labels:[]},{...issue,body:'PING\n'}]) assert.equal(evaluateHandshake(policy,policy.repo,candidate),null);
 assert.equal(evaluateHandshake({...policy,authorIds:[]},policy.repo,issue),null);
});
