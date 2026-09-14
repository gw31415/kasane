if exists('g:autoloaded_kasane')
  finish
endif
let g:autoloaded_kasane = 1

let s:job = v:null
let s:callback = v:null
let s:nvim_pending = ''

function! s:dispatch(line) abort
  if empty(a:line)
    return
  endif
  try
    let message = json_decode(a:line)
  catch
    let message = {'version': 1, 'type': 'error', 'error': {
          \ 'code': 'invalid_child_output', 'message': v:exception}}
  endtry
  if type(s:callback) == v:t_func
    call call(s:callback, [message])
  endif
endfunction

function! s:on_vim_stdout(_channel, line) abort
  call s:dispatch(a:line)
endfunction

function! s:on_nvim_stdout(_job, chunks, _event) abort
  if empty(a:chunks)
    return
  endif
  let chunks = copy(a:chunks)
  let chunks[0] = s:nvim_pending . chunks[0]
  let s:nvim_pending = remove(chunks, -1)
  for line in chunks
    call s:dispatch(line)
  endfor
endfunction

function! kasane#start(callback, ...) abort
  if s:job isnot v:null
    throw 'kasane: already started'
  endif
  let command = a:0 ? a:1 : ['kasane', '--ndjson', '--literal-only']
  let s:callback = a:callback
  if has('nvim')
    let s:job = jobstart(command, {
          \ 'on_stdout': function('s:on_nvim_stdout'),
          \ 'stdout_buffered': v:false})
    if s:job <= 0
      let s:job = v:null
      throw 'kasane: failed to start child process'
    endif
  else
    let s:job = job_start(command, {
          \ 'out_cb': function('s:on_vim_stdout'),
          \ 'out_mode': 'nl'})
    if job_status(s:job) !=# 'run'
      let s:job = v:null
      throw 'kasane: failed to start child process'
    endif
  endif
  return s:job
endfunction

function! kasane#send(message) abort
  if s:job is v:null
    throw 'kasane: not started'
  endif
  let line = json_encode(a:message) . "\n"
  if has('nvim')
    call chansend(s:job, line)
  else
    call ch_sendraw(job_getchannel(s:job), line)
  endif
endfunction

function! kasane#query(query) abort
  call kasane#send({
        \ 'version': 1,
        \ 'type': 'query',
        \ 'request_id': reltimefloat(reltime()),
        \ 'query': a:query})
endfunction

function! kasane#stop() abort
  if s:job is v:null
    return
  endif
  call kasane#send({'version': 1, 'type': 'shutdown'})
  let s:job = v:null
  let s:callback = v:null
  let s:nvim_pending = ''
endfunction
