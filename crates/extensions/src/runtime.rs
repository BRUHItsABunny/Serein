use crate::imports::{self, HostImports, Kind, NoHostImports, Reply, status};
use crate::{
	Capability, Error, ExtensionKind, Invocation, MAX_IO_BYTES, MAX_MODULE_BYTES, Manifest, Output,
	Package,
};
use std::collections::BTreeSet;
use wasmi::{
	Caller, Config, EnforcedLimits, Engine, Extern, ExternType, FuncType, Instance, Linker, Memory,
	Module, Store, StoreLimits, StoreLimitsBuilder, TrapCode, ValType,
};

const MEMORY_BYTES: usize = 16 * 1024 * 1024;
const FUEL: u64 = 10_000_000;
/// Extra fuel an invocation gets per byte of its encoded input. Decoding JSON in the
/// sandbox costs roughly 70 to 200 fuel per byte, and the input's size is mostly the
/// snapshot Serein chose to send, so a large snapshot must not leave the plugin's own work
/// without fuel: a full 256 KiB input gets about 49,000,000 in all.
pub const INPUT_BYTE_FUEL: u64 = 150;

fn engine() -> Engine {
	let mut config = Config::default();
	config
		.consume_fuel(true)
		.allow_start_fn(false)
		.ignore_custom_sections(true)
		.set_max_recursion_depth(128)
		.set_min_stack_height(4096)
		.set_max_stack_height(256 * 1024)
		.set_max_cached_stacks(0)
		.enforced_limits(EnforcedLimits::strict());
	Engine::new(&config)
}

fn module(engine: &Engine, bytes: &[u8]) -> Result<Module, Error> {
	if bytes.len() > MAX_MODULE_BYTES {
		return Err(Error::Limit);
	}
	let module = Module::new(engine, bytes).map_err(|_| Error::Module)?;
	if !matches!(module.get_export("memory"), Some(ExternType::Memory(_)))
		|| !matches!(module.get_export("serein_alloc"), Some(ExternType::Func(ty)) if ty == FuncType::new([ValType::I32], [ValType::I32]))
		|| !matches!(module.get_export("serein_invoke"), Some(ExternType::Func(ty)) if ty == FuncType::new([ValType::I32, ValType::I32], [ValType::I64]))
	{
		return Err(Error::Module);
	}
	Ok(module)
}

/// Capabilities the module's imports require. Every import must be a known `serein` host
/// function with its exact signature; nothing else may be imported.
fn required_capabilities(module: &Module) -> Result<BTreeSet<Capability>, Error> {
	let mut required = BTreeSet::new();
	for import in module.imports() {
		let host = imports::find(import.name())
			.filter(|_| import.module() == imports::IMPORT_MODULE)
			.ok_or(Error::Module)?;
		let expected = match host.kind {
			Kind::ClockNowMs => FuncType::new([], [ValType::I64]),
			Kind::RandomFill
			| Kind::DbExecute
			| Kind::ResultRead
			| Kind::HttpsRequest
			| Kind::Broadcast
			| Kind::HasSubscribers
			| Kind::FileRequest
			| Kind::AttachmentFetch
			| Kind::SpeechRequest => FuncType::new([ValType::I32, ValType::I32], [ValType::I32]),
			Kind::FileWrite | Kind::SpeechSubmit => {
				FuncType::new([ValType::I32; 4], [ValType::I32])
			}
			Kind::MediaRead => FuncType::new([ValType::I32; 3], [ValType::I32]),
			Kind::JournalRead | Kind::TopicRead => FuncType::new([ValType::I32], [ValType::I32]),
		};
		if !matches!(import.ty(), ExternType::Func(ty) if *ty == expected) {
			return Err(Error::Module);
		}
		required.extend(host.capability);
	}
	Ok(required)
}

pub(crate) fn validate_module(bytes: &[u8], manifest: &Manifest) -> Result<(), Error> {
	let engine = engine();
	let module = module(&engine, bytes)?;
	if !required_capabilities(&module)?
		.iter()
		.all(|capability| manifest.capabilities.contains(capability))
	{
		return Err(Error::Capability);
	}
	instantiate(
		&engine,
		&module,
		Box::new(NoHostImports),
		MEMORY_BYTES,
		FUEL,
	)
	.map(|_| ())
}

// Classify only engine-owned codes: never surface Wasm-provided text or input/output bytes.
fn execution_error(error: wasmi::Error) -> Error {
	match error.as_trap_code() {
		Some(TrapCode::OutOfFuel) => Error::Fuel,
		Some(TrapCode::GrowthOperationLimited | TrapCode::OutOfSystemMemory) => Error::Memory,
		Some(TrapCode::StackOverflow) => Error::Stack,
		Some(_) => Error::Trap,
		None => match error.kind() {
			wasmi::errors::ErrorKind::Memory(_) | wasmi::errors::ErrorKind::Table(_) => {
				Error::Memory
			}
			_ => Error::Execution,
		},
	}
}

struct HostState {
	limits: StoreLimits,
	services: Box<dyn HostImports>,
	calls: u32,
	/// Reply of the last variable-size call, until `result_read` copies it.
	pending: Option<Vec<u8>>,
	/// The current media batch's binary payload, for `media_read`.
	media: Vec<u8>,
	/// A media worker's instance, whose copies cost what Wasm's own do.
	media_worker: bool,
}

fn exported_memory(caller: &Caller<'_, HostState>) -> Result<Memory, wasmi::Error> {
	match caller.get_export("memory") {
		Some(Extern::Memory(memory)) => Ok(memory),
		_ => Err(TrapCode::MemoryOutOfBounds.into()),
	}
}

/// Validates a `(pointer, length)` pair from Wasm; `None` when `length` is negative or over
/// `max`.
fn span(pointer: i32, length: i32, max: u32) -> Option<(usize, usize)> {
	let length = u32::try_from(length).ok().filter(|length| *length <= max)?;
	Some((pointer as u32 as usize, length as usize))
}

/// Charges one host call plus `bytes` copied, trapping when the call budget or fuel runs out.
fn charge(caller: &mut Caller<'_, HostState>, bytes: u64) -> Result<(), wasmi::Error> {
	charge_fuel(caller, bytes.saturating_mul(imports::BYTE_FUEL))
}

/// Charges one host call that copies `bytes` of media or file data: in a media worker at
/// the rate of Wasm's own `memory.copy`, elsewhere like any other copy.
fn charge_media(caller: &mut Caller<'_, HostState>, bytes: u64) -> Result<(), wasmi::Error> {
	if caller.data().media_worker {
		charge_fuel(caller, bytes.div_ceil(imports::MEDIA_COPY_BYTES_PER_FUEL))
	} else {
		charge(caller, bytes)
	}
}

fn charge_fuel(caller: &mut Caller<'_, HostState>, copied: u64) -> Result<(), wasmi::Error> {
	let state = caller.data_mut();
	if state.calls >= imports::MAX_HOST_CALLS {
		return Err(TrapCode::OutOfFuel.into());
	}
	state.calls += 1;
	let cost = imports::CALL_FUEL.saturating_add(copied);
	let fuel = caller.get_fuel()?;
	if fuel < cost {
		caller.set_fuel(0)?;
		return Err(TrapCode::OutOfFuel.into());
	}
	caller.set_fuel(fuel - cost)
}

/// Keeps a variable-size reply pending for `result_read`, charging its bytes now so the read
/// only charges a call; returns the reply length or a status code.
fn hold(caller: &mut Caller<'_, HostState>, reply: Reply) -> Result<i32, wasmi::Error> {
	let (code, bytes) = match reply {
		Reply::Ok(bytes) if bytes.len() <= imports::MAX_REPLY_BYTES => (bytes.len() as i32, bytes),
		Reply::Ok(_) => (
			status::FAILED,
			b"Result exceeds 256 KiB; select fewer rows or columns".to_vec(),
		),
		Reply::Failed(message) => {
			let mut end = message.len().min(imports::MAX_ERROR_BYTES);
			while !message.is_char_boundary(end) {
				end -= 1;
			}
			(status::FAILED, message.as_bytes()[..end].to_vec())
		}
		Reply::Unavailable => return Ok(status::UNAVAILABLE),
	};
	charge(caller, bytes.len() as u64)?;
	caller.data_mut().pending = Some(bytes);
	Ok(code)
}

fn linker(engine: &Engine) -> Result<Linker<HostState>, Error> {
	let mut linker = Linker::new(engine);
	let module = imports::IMPORT_MODULE;
	linker
		.func_wrap(
			module,
			"clock_now_ms",
			|mut caller: Caller<'_, HostState>| {
				charge(&mut caller, 0)?;
				Ok(caller
					.data_mut()
					.services
					.now_ms()
					.filter(|ms| *ms >= 0)
					.unwrap_or(-1))
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"random_fill",
			|mut caller: Caller<'_, HostState>, pointer: i32, length: i32| {
				let Some((pointer, length)) = span(pointer, length, imports::MAX_RANDOM_BYTES)
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge(&mut caller, length as u64)?;
				let mut bytes = vec![0; length];
				if !caller.data_mut().services.fill_random(&mut bytes) {
					return Ok(status::UNAVAILABLE);
				}
				exported_memory(&caller)?
					.write(&mut caller, pointer, &bytes)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				Ok(status::OK)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"db_execute",
			|mut caller: Caller<'_, HostState>, pointer: i32, length: i32| {
				// Any earlier unread reply is discarded, so at most one is ever held.
				caller.data_mut().pending = None;
				let Some((pointer, length)) = span(pointer, length, imports::MAX_DB_REQUEST_BYTES)
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge(&mut caller, length as u64)?;
				let mut request = vec![0; length];
				exported_memory(&caller)?
					.read(&caller, pointer, &mut request)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				let reply = caller.data_mut().services.db_execute(&request);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"https_request",
			|mut caller: Caller<'_, HostState>, pointer: i32, length: i32| {
				caller.data_mut().pending = None;
				let Some((pointer, length)) =
					span(pointer, length, imports::MAX_HTTPS_REQUEST_BYTES)
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge(&mut caller, length as u64)?;
				let mut request = vec![0; length];
				exported_memory(&caller)?
					.read(&caller, pointer, &mut request)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				let reply = caller.data_mut().services.https_request(&request);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"file_request",
			|mut caller: Caller<'_, HostState>, pointer: i32, length: i32| {
				caller.data_mut().pending = None;
				let Some((pointer, length)) =
					span(pointer, length, crate::files::MAX_FILE_REQUEST_BYTES)
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge(&mut caller, length as u64)?;
				let mut request = vec![0; length];
				exported_memory(&caller)?
					.read(&caller, pointer, &mut request)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				let reply = caller.data_mut().services.file_request(&request);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"attachment_fetch",
			|mut caller: Caller<'_, HostState>, pointer: i32, length: i32| {
				caller.data_mut().pending = None;
				let Some((pointer, length)) =
					span(pointer, length, crate::files::MAX_FILE_REQUEST_BYTES)
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge(&mut caller, length as u64)?;
				let mut request = vec![0; length];
				exported_memory(&caller)?
					.read(&caller, pointer, &mut request)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				let reply = caller.data_mut().services.attachment_fetch(&request);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"file_write",
			|mut caller: Caller<'_, HostState>,
			 pointer: i32,
			 length: i32,
			 data: i32,
			 data_length: i32| {
				caller.data_mut().pending = None;
				let (Some((pointer, length)), Some((data, data_length))) = (
					span(pointer, length, crate::files::MAX_FILE_REQUEST_BYTES),
					span(data, data_length, crate::files::MAX_FILE_WRITE_BYTES),
				) else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge_media(&mut caller, (length + data_length) as u64)?;
				let memory = exported_memory(&caller)?;
				let mut header = vec![0; length];
				let mut bytes = vec![0; data_length];
				memory
					.read(&caller, pointer, &mut header)
					.and_then(|()| memory.read(&caller, data, &mut bytes))
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				let reply = caller.data_mut().services.file_write(&header, &bytes);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"speech_request",
			|mut caller: Caller<'_, HostState>, pointer: i32, length: i32| {
				caller.data_mut().pending = None;
				let Some((pointer, length)) =
					span(pointer, length, crate::speech::MAX_SPEECH_REQUEST_BYTES)
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge(&mut caller, length as u64)?;
				let mut request = vec![0; length];
				exported_memory(&caller)?
					.read(&caller, pointer, &mut request)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				let reply = caller.data_mut().services.speech_request(&request);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"speech_submit",
			|mut caller: Caller<'_, HostState>,
			 pointer: i32,
			 length: i32,
			 data: i32,
			 data_length: i32| {
				caller.data_mut().pending = None;
				let (Some((pointer, length)), Some((data, data_length))) = (
					span(pointer, length, crate::speech::MAX_SPEECH_REQUEST_BYTES),
					span(data, data_length, crate::speech::MAX_SPEECH_CLIP_BYTES),
				) else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge_media(&mut caller, (length + data_length) as u64)?;
				let memory = exported_memory(&caller)?;
				let mut header = vec![0; length];
				let mut samples = vec![0; data_length];
				memory
					.read(&caller, pointer, &mut header)
					.and_then(|()| memory.read(&caller, data, &mut samples))
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				let reply = caller.data_mut().services.speech_submit(&header, &samples);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"media_read",
			|mut caller: Caller<'_, HostState>, pointer: i32, offset: i32, length: i32| {
				let (Ok(offset), Some((pointer, length))) = (
					u32::try_from(offset),
					span(pointer, length, crate::media::MAX_MEDIA_DATA_BYTES),
				) else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				let offset = offset as usize;
				let Some(end) = offset
					.checked_add(length)
					.filter(|end| *end <= caller.data().media.len())
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge_media(&mut caller, length as u64)?;
				let bytes = caller.data().media[offset..end].to_vec();
				exported_memory(&caller)?
					.write(&mut caller, pointer, &bytes)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				Ok(length as i32)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"broadcast",
			|mut caller: Caller<'_, HostState>, pointer: i32, length: i32| {
				let Some((pointer, length)) =
					span(pointer, length, crate::topics::MAX_REQUEST_BYTES)
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge(&mut caller, length as u64)?;
				let mut request = vec![0; length];
				exported_memory(&caller)?
					.read(&caller, pointer, &mut request)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				Ok(caller.data_mut().services.broadcast(&request))
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"has_subscribers",
			|mut caller: Caller<'_, HostState>, pointer: i32, length: i32| {
				charge(&mut caller, 0)?;
				let Some((pointer, length)) = span(pointer, length, 64) else {
					return Ok(status::INVALID);
				};
				let mut topic = vec![0; length];
				exported_memory(&caller)?
					.read(&caller, pointer, &mut topic)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				let Ok(topic) = String::from_utf8(topic) else {
					return Ok(status::INVALID);
				};
				Ok(caller.data_mut().services.has_subscribers(&topic))
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"topic_read",
			|mut caller: Caller<'_, HostState>, max: i32| {
				caller.data_mut().pending = None;
				charge(&mut caller, 0)?;
				let Some(max) = u32::try_from(max)
					.ok()
					.filter(|max| (1..=crate::topics::MAX_READ).contains(max))
				else {
					return Ok(status::INVALID);
				};
				let reply = caller.data_mut().services.topic_read(max);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"journal_read",
			|mut caller: Caller<'_, HostState>, max: i32| {
				caller.data_mut().pending = None;
				let Some(max) = u32::try_from(max)
					.ok()
					.filter(|max| (1..=imports::MAX_JOURNAL_ENTRIES).contains(max))
				else {
					charge(&mut caller, 0)?;
					return Ok(status::INVALID);
				};
				charge(&mut caller, 0)?;
				let reply = caller.data_mut().services.journal_read(max);
				hold(&mut caller, reply)
			},
		)
		.map_err(|_| Error::Execution)?;
	linker
		.func_wrap(
			module,
			"result_read",
			|mut caller: Caller<'_, HostState>, pointer: i32, capacity: i32| {
				charge(&mut caller, 0)?;
				let Some((pointer, capacity)) = span(pointer, capacity, i32::MAX as u32) else {
					return Ok(status::INVALID);
				};
				let Some(reply) = caller
					.data_mut()
					.pending
					.take_if(|reply| reply.len() <= capacity)
				else {
					return Ok(status::INVALID);
				};
				exported_memory(&caller)?
					.write(&mut caller, pointer, &reply)
					.map_err(|_| wasmi::Error::from(TrapCode::MemoryOutOfBounds))?;
				Ok(reply.len() as i32)
			},
		)
		.map_err(|_| Error::Execution)?;
	Ok(linker)
}

fn instantiate(
	engine: &Engine,
	module: &Module,
	services: Box<dyn HostImports>,
	memory: usize,
	fuel: u64,
) -> Result<(Store<HostState>, Instance), Error> {
	let limits = StoreLimitsBuilder::new()
		.memory_size(memory)
		.memories(1)
		.tables(1)
		.table_elements(4096)
		.instances(1)
		.trap_on_grow_failure(true)
		.build();
	let mut store = Store::new(
		engine,
		HostState {
			limits,
			services,
			calls: 0,
			pending: None,
			media: Vec::new(),
			media_worker: false,
		},
	);
	store.limiter(|state| &mut state.limits);
	store.set_fuel(fuel).map_err(|_| Error::Execution)?;
	let instance = linker(engine)?
		.instantiate_and_start(&mut store, module)
		.map_err(execution_error)?;
	Ok((store, instance))
}

/// Execute once without host services; a module importing any host function fails with
/// [`Error::Capability`]. See [`invoke_with`].
pub fn invoke(package: &Package, input: &Invocation) -> Result<Output, Error> {
	invoke_with(package, input, &[], Box::new(NoHostImports))
}

/// Execute once, on the host worker. All Wasm state is dropped before returning.
/// ABI: `serein_alloc(i32) -> i32`, `serein_invoke(i32, i32) -> i64`.
/// The result packs the output pointer in its high 32 bits and byte length in its low 32 bits.
/// Each host function the module imports needs its capability in `grants`; `services`
/// answers those calls for this invocation only.
pub fn invoke_with(
	package: &Package,
	input: &Invocation,
	grants: &[Capability],
	services: Box<dyn HostImports>,
) -> Result<Output, Error> {
	let bytes = prepare(package, input)?;
	let engine = engine();
	let module = granted_module(&engine, package, grants)?;
	let fuel = FUEL.saturating_add((bytes.len() as u64).saturating_mul(INPUT_BYTE_FUEL));
	let (mut store, instance) = instantiate(&engine, &module, services, MEMORY_BYTES, fuel)?;
	run(&mut store, &instance, &package.manifest, input, &bytes)
}

/// Checks the package and input and encodes the input for the module.
fn prepare(package: &Package, input: &Invocation) -> Result<Vec<u8>, Error> {
	if package.manifest.kind != ExtensionKind::Plugin || package.theme.is_some() {
		return Err(Error::Invalid);
	}
	package.manifest.validate()?;
	input
		.validate(&package.manifest)
		.map_err(|error| match error {
			Error::Invalid => Error::Input,
			Error::Limit => Error::InputLimit,
			other => other,
		})?;
	#[derive(serde::Serialize)]
	struct HostInvocation<'a> {
		#[serde(flatten)]
		input: &'a Invocation,
		host: crate::HostInfo,
	}
	let bytes = serde_json::to_vec(&HostInvocation {
		input,
		host: crate::HostInfo::current(),
	})
	.map_err(|_| Error::Input)?;
	if bytes.len() > MAX_IO_BYTES {
		return Err(Error::InputLimit);
	}
	Ok(bytes)
}

/// Compiles the module, refusing imports whose capability is not both declared and granted.
fn granted_module(
	engine: &Engine,
	package: &Package,
	grants: &[Capability],
) -> Result<Module, Error> {
	let module = module(engine, &package.wasm)?;
	if !required_capabilities(&module)?.iter().all(|capability| {
		grants.contains(capability) && package.manifest.capabilities.contains(capability)
	}) {
		return Err(Error::Capability);
	}
	Ok(module)
}

/// Runs `serein_invoke` once on an instance and validates what it returns.
fn run(
	store: &mut Store<HostState>,
	instance: &Instance,
	manifest: &Manifest,
	input: &Invocation,
	bytes: &[u8],
) -> Result<Output, Error> {
	let memory = instance
		.get_memory(&*store, "memory")
		.ok_or(Error::Module)?;
	let alloc = instance
		.get_typed_func::<i32, i32>(&*store, "serein_alloc")
		.map_err(|_| Error::Module)?;
	let invoke = instance
		.get_typed_func::<(i32, i32), i64>(&*store, "serein_invoke")
		.map_err(|_| Error::Module)?;
	let pointer = alloc
		.call(&mut *store, bytes.len() as i32)
		.map_err(execution_error)?;
	memory
		.write(&mut *store, pointer as u32 as usize, bytes)
		.map_err(|_| Error::Trap)?;
	let packed = invoke
		.call(&mut *store, (pointer, bytes.len() as i32))
		.map_err(execution_error)? as u64;
	let length = packed as u32 as usize;
	if length == 0 {
		return Err(Error::Handler);
	}
	if length > MAX_IO_BYTES {
		return Err(Error::OutputLimit);
	}
	let mut out = vec![0; length];
	memory
		.read(&*store, (packed >> 32) as usize, &mut out)
		.map_err(|_| Error::Output)?;
	let output: Output = serde_json::from_slice(&out).map_err(|_| Error::Output)?;
	output
		.validate(manifest, input)
		.map_err(|error| match error {
			Error::Limit => Error::OutputLimit,
			Error::Invalid => Error::Output,
			other => other,
		})?;
	Ok(output)
}

/// Linear memory a media instance may grow to.
pub const MEDIA_MEMORY_BYTES: usize = 64 * 1024 * 1024;
/// Fuel each media batch may spend, plus [`MEDIA_BYTE_FUEL`] per byte of its data.
pub const MEDIA_FUEL: u64 = 50_000_000;
/// Extra fuel per byte of a media batch's data, so a batch carrying a large picture has
/// room to read, convert and write it: a full 4 MiB batch gets about 117,000,000.
pub const MEDIA_BYTE_FUEL: u64 = 16;

/// A plugin instance that stays loaded across calls, so its memory carries state from one
/// media batch to the next. Each call gets fresh fuel and host-call budgets. After any
/// error the instance may be inconsistent; drop it and start a new one.
pub struct MediaInstance {
	store: Store<HostState>,
	instance: Instance,
	package: Package,
}

impl MediaInstance {
	pub fn new(
		package: Package,
		grants: &[Capability],
		services: Box<dyn HostImports>,
	) -> Result<Self, Error> {
		if package.manifest.kind != ExtensionKind::Plugin || package.theme.is_some() {
			return Err(Error::Invalid);
		}
		package.manifest.validate()?;
		let engine = engine();
		let module = granted_module(&engine, &package, grants)?;
		let (mut store, instance) =
			instantiate(&engine, &module, services, MEDIA_MEMORY_BYTES, MEDIA_FUEL)?;
		store.data_mut().media_worker = true;
		Ok(Self {
			store,
			instance,
			package,
		})
	}
	/// Bytes of linear memory the instance has grown to; it never shrinks.
	pub fn memory_bytes(&self) -> usize {
		self.instance
			.get_memory(&self.store, "memory")
			.map_or(0, |memory| memory.data_size(&self.store))
	}
	/// Runs one call with `data`, the batch's binary payload `media_read` copies from.
	pub fn invoke(&mut self, input: &Invocation, data: Vec<u8>) -> Result<Output, Error> {
		let bytes = prepare(&self.package, input)?;
		let fuel = MEDIA_FUEL.saturating_add((data.len() as u64).saturating_mul(MEDIA_BYTE_FUEL));
		self.store.set_fuel(fuel).map_err(|_| Error::Execution)?;
		let state = self.store.data_mut();
		state.calls = 0;
		state.pending = None;
		state.media = data;
		state.services.begin();
		let output = run(
			&mut self.store,
			&self.instance,
			&self.package.manifest,
			input,
			&bytes,
		);
		self.store.data_mut().media = Vec::new();
		output
	}
}
