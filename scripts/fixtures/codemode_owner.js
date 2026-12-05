const g=async p=>{const x=await tools.mcp__fixture__gitlab_api_get({path:"/api/v4"+p});if(typeof x==="string")throw new Error(x.slice(0,200));return x.data??x};
const me=await g("/user"); const u=me.username;
const since="2026-11-27T13:00:00Z";
const pages=async base=>{let all=[];for(let p=1;p<=5;p++){const r=await g(`${base}&per_page=100&page=${p}`);all=all.concat(r);if(r.length<100)break}return all};
const approved=await pages(`/merge_requests?scope=all&approved_by_usernames[]=${u}&updated_after=${since}`);
const counts={};for(const mr of approved)counts[mr.project_id]=(counts[mr.project_id]??0)+1;
const notes=await Promise.all(approved.slice(0,3).map(mr=>g(`/merge_requests/${mr.id}/notes`)));
return {total:approved.length,counts,noteAuthors:notes.map(xs=>xs[0].author)};
