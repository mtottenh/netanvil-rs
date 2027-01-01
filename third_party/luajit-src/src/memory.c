/*
** Keeps LuaJIT intact when its allocator refuses memory.
**
** LuaJIT raises an error wherever an allocation fails, but parts of it do not
** survive that:
** - The garbage collector, when compiled code runs it. It has replaced the
**   number of the running trace with the state "GC" by then, and unwinding
**   uses that as the number of a trace.
** - The trace compiler, before it has set up the trace. It then blacklists the
**   start of the previous trace, whose function may be gone.
** - The end of a trace, when it has to grow the stack. The position in the
**   script is not restored yet.
** - Side traces that begin with creating the objects that the trace before them
**   got by without ("allocation sinking"). Unwinding restores a state in which
**   these objects exist already.
**
** Allocations of the first three never fail here. They need little: the collector
** only allocates to replace the string table by one of half the size, recording
** ends when it goes over the limit, and the size of the stack is limited. The
** last would let a script allocate without end, so this optimization is off.
**
** All other code can fail at any size, including compiled code.
**
** The build renames the functions of LuaJIT that take and return the
** allocator, and the ones here take their place.
*/

#include <stdlib.h>

#include "lua.h"

#include "lj_obj.h"
#include "lj_dispatch.h"
#include "lj_frame.h"
#include "lj_jit.h"
#include "lj_trace.h"

lua_State *netanvil_original_newstate(lua_Alloc f, void *ud);
lua_Alloc netanvil_original_getallocf(lua_State *L, void **ud);

/* Lifts the limit of the allocator, or puts it back. */
typedef void (*Lift)(void *ud, int lifted);

typedef struct Memory {
  lua_Alloc f;		/* The allocator of the user. */
  void *ud;
  lua_State *L;		/* The main coroutine, once the state is complete. */
  Lift lift;
  void *lift_ud;
} Memory;

/* Can the code that allocates cope with an error? */
static int may_fail(global_State *g)
{
#if LJ_HASJIT
  /* The one that is running. The compiler may refer to one that has ended. */
  GCobj *o = gcref(g->cur_L);
  void *cf = o ? cframe_raw(gco2th(o)->cframe) : NULL;
  /* The compiler runs in protected calls, which have negative numbers here.
  ** Without one, it is the script being recorded that allocates.
  */
  if (G2J(g)->state != LJ_TRACE_IDLE && cf && cframe_nres(cf) < 0) {
    lj_trace_abort(g);
    return 0;
  }
#endif
  return g->vmstate != ~LJ_VMST_GC && g->vmstate != ~LJ_VMST_EXIT;
}

static void *allocate(void *ud, void *ptr, size_t osize, size_t nsize)
{
  Memory *m = (Memory *)ud;
  void *p;
  if (nsize == 0) {
    /* The last block of a state contains the coroutine `L`. */
    int last = m->L && ptr == (void *)L2GG(m->L);
    m->f(m->ud, ptr, osize, 0);
    if (last)
      free(m);
    return NULL;
  }
  p = m->f(m->ud, ptr, osize, nsize);
  if (LJ_LIKELY(p != NULL))
    return p;
  /* No code expects that shrinking fails. */
  if (m->lift && (nsize <= osize || !may_fail(G(m->L)))) {
    m->lift(m->lift_ud, 1);
    p = m->f(m->ud, ptr, osize, nsize);
    m->lift(m->lift_ud, 0);
  }
  return p;
}

LUA_API lua_State *lua_newstate(lua_Alloc f, void *ud)
{
  Memory *m = (Memory *)calloc(1, sizeof(Memory));
  if (m == NULL)
    return NULL;
  m->f = f;
  m->ud = ud;
  m->L = netanvil_original_newstate(allocate, m);
  if (m->L == NULL) {
    free(m);
    return NULL;
  }
  return m->L;
}

LUA_API lua_Alloc lua_getallocf(lua_State *L, void **ud)
{
  global_State *g = G(L);
  Memory *m = (Memory *)g->allocd;
  if (g->allocf != allocate)	/* The state is from luaL_newstate. */
    return netanvil_original_getallocf(L, ud);
  if (ud) *ud = m->ud;
  return m->f;
}

/* Nothing uses it, and it would replace the function above. */
LUA_API void lua_setallocf(lua_State *L, lua_Alloc f, void *ud)
{
  UNUSED(L); UNUSED(f); UNUSED(ud);
  abort();
}

/*
** Set the function that lifts the limit when an allocation must not fail. Call
** this after opening the library "jit", which sets the optimizations, and before
** running scripts. Returns 0 if the state has another allocator.
**
** Programs that need this symbol cannot be linked to a LuaJIT that was not built
** by this crate.
*/
int netanvil_luajit_keep_intact(lua_State *L, Lift lift, void *ud)
{
  Memory *m = (Memory *)G(L)->allocd;
  if (G(L)->allocf != allocate)
    return 0;
#if LJ_HASJIT
  G2J(G(L))->flags &= ~(uint32_t)JIT_F_OPT_SINK;
#endif
  m->lift = lift;
  m->lift_ud = ud;
  return 1;
}
