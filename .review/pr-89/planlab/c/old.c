#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include "sqlite3.h"
static double now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec*1e3+t.tv_nsec/1e6;}
int main(int c,char**v){sqlite3*db;sqlite3_open(v[1],&db);FILE*f=fopen(v[2],"r");
 typedef struct{char s[32];long l;char k[16];char n[64];}K;K*ks=0;int n=0;K x;
 while(fscanf(f,"%31s\t%ld\t%15s\t%63s\n",x.s,&x.l,x.k,x.n)==4){ks=realloc(ks,sizeof(K)*(n+1));ks[n++]=x;}
 const char*sql="DELETE FROM edges WHERE source = ?1 AND line = ?2 AND kind = ?3 AND resolved_by IS NOT NULL AND target IN (SELECT id FROM nodes WHERE name = ?4)";
 sqlite3_stmt*st;sqlite3_prepare_v2(db,sql,-1,&st,0);double t[3];long rows=0;
 for(int r=0;r<3;r++){sqlite3_exec(db,"BEGIN",0,0,0);rows=0;double a=now();
  for(int i=0;i<n;i++){sqlite3_bind_text(st,1,ks[i].s,-1,0);sqlite3_bind_int64(st,2,ks[i].l);sqlite3_bind_text(st,3,ks[i].k,-1,0);sqlite3_bind_text(st,4,ks[i].n,-1,0);sqlite3_step(st);rows+=sqlite3_changes(db);sqlite3_reset(st);}
  t[r]=now()-a;sqlite3_exec(db,"ROLLBACK",0,0,0);}
 double m=t[0]>t[1]?(t[1]>t[2]?t[1]:(t[0]>t[2]?t[2]:t[0])):(t[0]>t[2]?t[0]:(t[1]>t[2]?t[2]:t[1]));
 printf("%9.1f ms  rows=%ld  stmts=%d (single tx; real code autocommits each)\n",m,rows,n);}
