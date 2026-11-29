//! Instruction decoding, CPI nesting, and instruction-shaped pipe wiring.
//!
//! # Components
//!
//! - [`InstructionMetadata`] — slot/tx-context surrounding a single instruction
//!   (`stack_height`, `index`, `absolute_path` for CPI tree position).
//! - [`InstructionDecoder`] — user trait mapping raw `Instruction` → typed
//!   `Self::InstructionType`.
//! - [`InstructionProcessorInputType<'a, T>`] — borrowed bundle delivered to
//!   processors (metadata + decoded body + nested children + raw).
//! - [`InstructionPipe`] / [`InstructionPipes`] — internal pipe wrapping
//!   decoder + processor + filters; constructed by `PipelineBuilder`.
//! - [`NestedInstruction`] / [`NestedInstructions`] — recursive CPI tree
//!   rebuilt from the flat `(InstructionMetadata, Instruction)` list.
//! - [`UnsafeNestedBuilder`] — internal builder that turns a flat list into a
//!   nested tree in one pass, keeping a raw pointer to the last node of each
//!   level (the safety invariant is documented inline).
//! - [`MAX_INSTRUCTION_STACK_DEPTH`] — Agave's CPI depth limit (9).

use {
    crate::{
        error::CarbonResult, filter::Filter, processor::Processor, transaction::TransactionMetadata,
    },
    async_trait::async_trait,
    solana_message::{AccountKeys, VersionedMessage},
    solana_pubkey::Pubkey,
    solana_transaction_status::{InnerInstructions, TransactionStatusMeta},
    std::{
        ops::{Deref, DerefMut},
        sync::Arc,
    },
};

/// Per-instruction context: which transaction it belongs to, the index of
/// its top-level instruction (itself, or the one it runs under), and where in
/// the CPI tree it sits.
#[derive(Debug, Clone)]
pub struct InstructionMetadata {
    pub transaction_metadata: Arc<TransactionMetadata>,
    pub stack_height: u32,
    pub index: u32,
    pub absolute_path: Vec<u8>,
}

#[derive(Debug)]
enum LogType {
    Start(usize), // stack_height
    Data,
    CU,
    Finish,
}

/// Agave's CPI depth limit, matching its `MAX_INSTRUCTION_STACK_DEPTH_SIMD_0268`
/// rather than the `MAX_INSTRUCTION_STACK_DEPTH` of 5 next to it.
///
/// Agave keeps both because it enforces the limit and has to know which one
/// applies to the bank it is executing. Carbon only parses what already ran, and
/// a transaction can never exceed the limit in force when it executed, so the
/// higher value is correct for both eras.
/// https://github.com/anza-xyz/agave/blob/master/program-runtime/src/execution_budget.rs#L7
pub const MAX_INSTRUCTION_STACK_DEPTH: usize = 9;

/// Prefix of the line Agave logs for `sol_log_data`, followed by one
/// space-separated base64 string per field.
/// https://github.com/anza-xyz/agave/blob/master/program-runtime/src/stable_log.rs
const PROGRAM_DATA_LOG_PREFIX: &str = "Program data: ";

impl InstructionMetadata {
    /// Decodes the events the program logged through `sol_log_data` at this
    /// instruction's path. Each `Program data:` field is tried independently.
    /// Empty for an inner instruction whose stack height is neither recorded
    /// nor in the logs.
    pub fn decode_log_events<T>(&self, mut decode: impl FnMut(&[u8]) -> Option<T>) -> Vec<T> {
        self.extract_event_log_data()
            .into_iter()
            .filter_map(|log| decode(&log))
            .collect()
    }

    fn extract_event_log_data(&self) -> Vec<Vec<u8>> {
        let logs = match &self.transaction_metadata.meta.log_messages {
            Some(logs) => logs,
            None => return Vec::new(),
        };

        if self.has_assumed_stack_height() {
            return Vec::new();
        }

        let TransactionMetadata { message, meta, .. } = self.transaction_metadata.as_ref();
        let account_keys =
            AccountKeys::new(message.static_account_keys(), Some(&meta.loaded_addresses));
        let top_level_programs: Vec<Option<&Pubkey>> = message
            .instructions()
            .iter()
            .map(|instruction| account_keys.get(instruction.program_id_index as usize))
            .collect();
        let mut next_top_level = 0;
        let mut top_level_index = None;

        let mut extracted_logs = Vec::new();
        let mut current_stack_height = 0usize;
        let mut last_stack_height = 0usize;

        let mut position_at_level: std::collections::HashMap<usize, u8> =
            std::collections::HashMap::new();

        for log in logs {
            let parsed_log = self.parse_log(log);

            match parsed_log {
                LogType::Start(stack_height) => {
                    current_stack_height = stack_height;

                    if stack_height == 1 {
                        top_level_index = log
                            .split_whitespace()
                            .nth(1)
                            .and_then(|program_id| program_id.parse::<Pubkey>().ok())
                            .and_then(|program_id| {
                                (next_top_level..top_level_programs.len())
                                    .find(|&index| top_level_programs[index] == Some(&program_id))
                            });
                        if let Some(index) = top_level_index {
                            next_top_level = index + 1;
                        }
                    }

                    let current_pos = if stack_height > last_stack_height {
                        0
                    } else {
                        position_at_level
                            .get(&stack_height)
                            .map(|&pos| pos + 1)
                            .unwrap_or(0)
                    };

                    position_at_level.insert(stack_height, current_pos);
                    last_stack_height = stack_height;
                }
                LogType::Finish => {
                    current_stack_height = current_stack_height.saturating_sub(1);
                }
                _ => {}
            }

            if current_stack_height == 0 || !matches!(parsed_log, LogType::Data) {
                continue;
            }
            let Some(top_level_index) = top_level_index else {
                continue;
            };
            let current_path: Vec<u8> = std::iter::once(top_level_index as u8)
                .chain(
                    (2..=current_stack_height)
                        .map(|level| position_at_level.get(&level).copied().unwrap_or(0)),
                )
                .collect();

            if current_path == self.absolute_path {
                if let Some(fields) = log.strip_prefix(PROGRAM_DATA_LOG_PREFIX) {
                    extracted_logs.extend(fields.split_whitespace().filter_map(|field| {
                        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, field)
                            .ok()
                    }));
                }
            }
        }

        extracted_logs
    }

    fn has_assumed_stack_height(&self) -> bool {
        let TransactionMetadata { message, meta, .. } = self.transaction_metadata.as_ref();

        self.stack_height > 1
            && meta.inner_instructions.iter().flatten().any(|group| {
                u32::from(group.index) == self.index
                    && lacks_stack_heights(group)
                    && stack_heights_from_logs(message, meta, group).is_none()
            })
    }

    fn parse_log(&self, log: &str) -> LogType {
        let parts: Vec<&str> = log.split_whitespace().collect();
        let ["Program", program_id, rest @ ..] = parts.as_slice() else {
            return LogType::Data;
        };
        if program_id.ends_with(':') {
            return LogType::Data;
        }

        match rest {
            ["invoke", depth] => depth
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<usize>()
                .map_or(LogType::Data, LogType::Start),
            ["success"] | ["failed:", ..] => LogType::Finish,
            ["consumed", ..] => LogType::CU,
            _ => LogType::Data,
        }
    }
}

pub(crate) fn lacks_stack_heights(group: &InnerInstructions) -> bool {
    !group.instructions.is_empty()
        && group
            .instructions
            .iter()
            .all(|inner| inner.stack_height.is_none())
}

/// Stack heights of an inner instruction group recorded without them, read from
/// the `invoke [n]` lines its top-level instruction logged. Some top-level
/// instructions log nothing, so they are matched to the logs by program. `None`
/// if the lines don't list the group's programs in order.
pub(crate) fn stack_heights_from_logs(
    message: &VersionedMessage,
    meta: &TransactionStatusMeta,
    group: &InnerInstructions,
) -> Option<Vec<u32>> {
    let account_keys =
        AccountKeys::new(message.static_account_keys(), Some(&meta.loaded_addresses));
    let invokes: Vec<(Pubkey, u32)> = meta
        .log_messages
        .iter()
        .flatten()
        .filter_map(|log| {
            let invoke = log.strip_prefix("Program ")?.strip_suffix(']')?;
            let (program_id, stack_height) = invoke.split_once(" invoke [")?;
            Some((program_id.parse().ok()?, stack_height.parse().ok()?))
        })
        .collect();
    let mut logged = invokes
        .chunk_by(|_, (_, stack_height)| *stack_height != 1)
        .filter(|lines| lines[0].1 == 1)
        .peekable();
    let (_, inner) = message
        .instructions()
        .iter()
        .map(|instruction| {
            let program_id = account_keys.get(instruction.program_id_index as usize);
            logged.next_if(|lines| Some(&lines[0].0) == program_id)
        })
        .nth(group.index as usize)??
        .split_first()?;
    let recorded = group
        .instructions
        .iter()
        .map(|inner| account_keys.get(inner.instruction.program_id_index as usize));

    inner
        .iter()
        .map(|(program_id, _)| Some(program_id))
        .eq(recorded)
        .then(|| {
            inner
                .iter()
                .map(|(_, stack_height)| *stack_height)
                .collect()
        })
}

pub type InstructionsWithMetadata = Vec<(InstructionMetadata, solana_instruction::Instruction)>;

/// User-implemented decoder mapping a raw `solana_instruction::Instruction`
/// to a typed `Self::InstructionType`. Returning `None` skips the
/// instruction for this pipe.
pub trait InstructionDecoder<'a> {
    type InstructionType;

    fn decode_instruction(
        &self,
        instruction: &'a solana_instruction::Instruction,
    ) -> Option<Self::InstructionType>;
}

/// Borrowed bundle delivered to a
/// `Processor<InstructionProcessorInputType<T>>`: metadata, decoded body, child
/// CPIs, and the raw instruction.
#[derive(Debug)]
pub struct InstructionProcessorInputType<'a, T> {
    pub metadata: &'a InstructionMetadata,
    pub decoded_instruction: &'a T,
    pub nested_instructions: &'a NestedInstructions,
    pub raw_instruction: &'a solana_instruction::Instruction,
}

pub struct InstructionPipe<T: Send, P> {
    decoder: Box<dyn for<'a> InstructionDecoder<'a, InstructionType = T> + Send + Sync + 'static>,
    processor: P,
    filters: Vec<Box<dyn Filter + 'static>>,
}

impl<T: Send, P> InstructionPipe<T, P> {
    pub fn new(
        decoder: Box<
            dyn for<'a> InstructionDecoder<'a, InstructionType = T> + Send + Sync + 'static,
        >,
        processor: P,
        filters: Vec<Box<dyn Filter + 'static>>,
    ) -> Self {
        Self {
            decoder,
            processor,
            filters,
        }
    }
}

#[async_trait]
pub trait InstructionPipes<'a>: Send + Sync {
    async fn run(&mut self, nested_instruction: &NestedInstruction) -> CarbonResult<()>;

    fn filters(&self) -> &[Box<dyn Filter + 'static>];
}

#[async_trait]
impl<T, P> InstructionPipes<'_> for InstructionPipe<T, P>
where
    T: Send + Sync + 'static,
    P: for<'a> Processor<InstructionProcessorInputType<'a, T>> + Send + Sync + 'static,
{
    async fn run(&mut self, nested_instruction: &NestedInstruction) -> CarbonResult<()> {
        if let Some(decoded_instruction) = self
            .decoder
            .decode_instruction(&nested_instruction.instruction)
        {
            let data = InstructionProcessorInputType {
                metadata: &nested_instruction.metadata,
                decoded_instruction: &decoded_instruction,
                nested_instructions: &nested_instruction.inner_instructions,
                raw_instruction: &nested_instruction.instruction,
            };

            self.processor.process(&data).await?;
        }

        Ok(())
    }

    fn filters(&self) -> &[Box<dyn Filter + 'static>] {
        &self.filters
    }
}

/// A node in the CPI tree: one instruction plus the inner instructions
/// it invoked.
#[derive(Debug, Clone)]
pub struct NestedInstruction {
    pub metadata: InstructionMetadata,
    pub instruction: solana_instruction::Instruction,
    pub inner_instructions: NestedInstructions,
}

/// Ordered collection of `NestedInstruction`s — typically the
/// instructions of one transaction or one CPI subtree. Derefs to
/// `&[NestedInstruction]`.
#[derive(Debug, Default)]
pub struct NestedInstructions(pub Vec<NestedInstruction>);

impl NestedInstructions {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn push(&mut self, nested_instruction: NestedInstruction) {
        self.0.push(nested_instruction);
    }
}

impl Deref for NestedInstructions {
    type Target = [NestedInstruction];

    fn deref(&self) -> &[NestedInstruction] {
        &self.0[..]
    }
}

impl DerefMut for NestedInstructions {
    fn deref_mut(&mut self) -> &mut [NestedInstruction] {
        &mut self.0[..]
    }
}

impl Clone for NestedInstructions {
    fn clone(&self) -> Self {
        NestedInstructions(self.0.clone())
    }
}

impl IntoIterator for NestedInstructions {
    type Item = NestedInstruction;
    type IntoIter = std::vec::IntoIter<NestedInstruction>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl From<InstructionsWithMetadata> for NestedInstructions {
    fn from(instructions: InstructionsWithMetadata) -> Self {
        // One slot per top-level instruction, so the top-level vector never
        // grows. `UnsafeNestedBuilder` is sound with any capacity.
        let estimated_capacity = instructions
            .iter()
            .filter(|(meta, _)| meta.stack_height == 1)
            .count();

        UnsafeNestedBuilder::new(estimated_capacity).build(instructions)
    }
}

pub struct UnsafeNestedBuilder {
    nested_ixs: Vec<NestedInstruction>,
    level_ptrs: [Option<*mut NestedInstruction>; MAX_INSTRUCTION_STACK_DEPTH],
}

impl UnsafeNestedBuilder {
    pub fn new(capacity: usize) -> Self {
        Self {
            nested_ixs: Vec::with_capacity(capacity),
            level_ptrs: [None; MAX_INSTRUCTION_STACK_DEPTH],
        }
    }

    pub fn build(mut self, instructions: InstructionsWithMetadata) -> NestedInstructions {
        for (metadata, instruction) in instructions {
            let stack_height = metadata.stack_height as usize;

            assert!(stack_height > 0);
            assert!(stack_height <= MAX_INSTRUCTION_STACK_DEPTH);

            for ptr in &mut self.level_ptrs[stack_height..] {
                *ptr = None;
            }

            let new_instruction = NestedInstruction {
                metadata,
                instruction,
                inner_instructions: NestedInstructions::default(),
            };

            // SAFETY: `level_ptrs[k]` points to the last node pushed at stack
            // height `k + 1`. Before a node of height `h` is pushed, the
            // pointers for heights above `h` have been cleared, and the one for
            // height `h`, which points into the vector being pushed to, is
            // overwritten right after the push. The pointers for lower heights
            // point to the ancestors themselves, which sit in vectors the push
            // doesn't touch. So no pointer a reallocation leaves dangling is
            // ever read, and none outlives `build`.
            unsafe {
                if stack_height == 1 {
                    self.nested_ixs.push(new_instruction);
                    let ptr = self.nested_ixs.last_mut().unwrap_unchecked() as *mut _;
                    self.level_ptrs[0] = Some(ptr);
                } else if let Some(parent_ptr) = self.level_ptrs[stack_height - 2] {
                    (*parent_ptr).inner_instructions.push(new_instruction);
                    let ptr = (*parent_ptr)
                        .inner_instructions
                        .last_mut()
                        .unwrap_unchecked() as *mut _;
                    self.level_ptrs[stack_height - 1] = Some(ptr);
                }
            }
        }

        NestedInstructions(self.nested_ixs)
    }
}

#[cfg(test)]
mod tests {

    use {
        super::*,
        solana_instruction::{AccountMeta, Instruction},
        std::str::FromStr,
    };

    fn create_instruction_with_metadata(
        index: u32,
        stack_height: u32,
        absolute_path: Vec<u8>,
    ) -> (InstructionMetadata, Instruction) {
        let logs = vec!["Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK invoke [1]".to_string(), "Program data: QMbN6CYIceLh9Vdh3ndmrpChVVDCYAykCoHLEYdQWNcAxLJNu7nWNHiJzugda0JT2xgyBCWGtm7/oWjb/wT2kcbwA0JRUuwSV88ABSiDPpXudmLYK2jIBhqh3sTXxnR7WMgtjWsyqjga53NruXU9Dj/hyRRE/RQ9xCEh3052KbW6tbtNksNK4HIr+0wAAAAAAAAAAAAAAACz/t2FxQIAAAAAAAAAAAAAACdJpynsFrOoMAAAAAAAAAD4JhBoAxAAAAAAAAAAAAAAhC8BAA==".to_string(), "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK consumed 91799 of 185765 compute units".to_string(), "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK success".to_string()];
        let metadata = InstructionMetadata {
            index,
            ..create_metadata_from_logs(absolute_path, stack_height, logs)
        };
        let instruction = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![AccountMeta::new(Pubkey::new_unique(), false)],
            data: vec![],
        };
        (metadata, instruction)
    }

    fn create_metadata_with_message(
        absolute_path: Vec<u8>,
        stack_height: u32,
        logs: Vec<String>,
        account_keys: Vec<Pubkey>,
        instructions: Vec<solana_message::compiled_instruction::CompiledInstruction>,
    ) -> InstructionMetadata {
        use solana_message::{legacy::Message as LegacyMessage, VersionedMessage};

        let message = VersionedMessage::Legacy(LegacyMessage {
            header: solana_message::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 0,
            },
            account_keys,
            recent_blockhash: solana_hash::Hash::default(),
            instructions,
        });

        InstructionMetadata {
            transaction_metadata: Arc::new(TransactionMetadata {
                meta: TransactionStatusMeta {
                    log_messages: Some(logs),
                    ..Default::default()
                },
                message,
                ..Default::default()
            }),
            stack_height,
            index: absolute_path.first().copied().unwrap_or(0) as u32,
            absolute_path,
        }
    }

    fn create_metadata_from_logs(
        absolute_path: Vec<u8>,
        stack_height: u32,
        logs: Vec<String>,
    ) -> InstructionMetadata {
        let programs: Vec<Pubkey> = logs
            .iter()
            .filter_map(|log| {
                log.strip_prefix("Program ")?
                    .strip_suffix(" invoke [1]")?
                    .parse()
                    .ok()
            })
            .collect();
        let instructions = (1..=programs.len())
            .map(
                |program_id_index| solana_message::compiled_instruction::CompiledInstruction {
                    program_id_index: program_id_index as u8,
                    accounts: vec![],
                    data: vec![],
                },
            )
            .collect();
        let account_keys = std::iter::once(Pubkey::new_unique())
            .chain(programs)
            .collect();

        create_metadata_with_message(
            absolute_path,
            stack_height,
            logs,
            account_keys,
            instructions,
        )
    }

    #[test]
    fn test_nested_instructions_single_level() {
        let instructions = vec![
            create_instruction_with_metadata(1, 1, vec![1]),
            create_instruction_with_metadata(2, 1, vec![2]),
        ];
        let nested_instructions: NestedInstructions = instructions.into();
        assert_eq!(nested_instructions.len(), 2);
        assert!(nested_instructions[0].inner_instructions.is_empty());
        assert!(nested_instructions[1].inner_instructions.is_empty());
    }

    #[test]
    fn test_nested_instructions_empty() {
        let instructions: InstructionsWithMetadata = vec![];
        let nested_instructions: NestedInstructions = instructions.into();
        assert!(nested_instructions.is_empty());
    }

    #[test]
    fn test_deep_nested_instructions() {
        let instructions = vec![
            create_instruction_with_metadata(0, 1, vec![0]),
            create_instruction_with_metadata(0, 1, vec![0]),
            create_instruction_with_metadata(1, 2, vec![0, 1]),
            create_instruction_with_metadata(1, 3, vec![0, 1, 1]),
            create_instruction_with_metadata(1, 3, vec![0, 1, 1]),
            create_instruction_with_metadata(1, 3, vec![0, 1, 1]),
            create_instruction_with_metadata(1, 3, vec![0, 1, 1]),
        ];

        let nested_instructions: NestedInstructions = instructions.into();
        assert_eq!(nested_instructions.len(), 2);
        assert_eq!(nested_instructions.0[1].inner_instructions.len(), 1);
    }

    fn decode_tiny_event(data: &[u8]) -> Option<u8> {
        match data {
            [9, value] => Some(*value),
            _ => None,
        }
    }

    #[test]
    fn test_decode_log_events_accepts_payloads_under_eight_bytes() {
        let metadata = create_metadata_from_logs(
            vec![0],
            1,
            vec![
                "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK invoke [1]".to_string(),
                "Program data: CSo=".to_string(),
                "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK success".to_string(),
            ],
        );

        assert_eq!(metadata.decode_log_events(decode_tiny_event), vec![42]);
    }

    #[test]
    fn test_decode_log_events_tries_each_program_data_field() {
        let metadata = create_metadata_from_logs(
            vec![0],
            1,
            vec![
                "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK invoke [1]".to_string(),
                "Program data: Kg== CSo= CSs=".to_string(),
                "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK success".to_string(),
            ],
        );

        let mut tried = 0;
        let events = metadata.decode_log_events(|data| {
            tried += 1;
            decode_tiny_event(data)
        });
        assert_eq!(events, vec![42, 43]);
        assert_eq!(tried, 3);
    }

    #[test]
    fn test_extract_event_log_data() {
        let logs = create_instruction_with_metadata(0, 1, vec![0])
            .0
            .extract_event_log_data();
        assert_eq!(logs.len(), 1);
        assert_eq!(
            logs[0],
            base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                "QMbN6CYIceLh9Vdh3ndmrpChVVDCYAykCoHLEYdQWNcAxLJNu7nWNHiJzugda0JT2xgyBCWGtm7/oWjb/wT2kcbwA0JRUuwSV88ABSiDPpXudmLYK2jIBhqh3sTXxnR7WMgtjWsyqjga53NruXU9Dj/hyRRE/RQ9xCEh3052KbW6tbtNksNK4HIr+0wAAAAAAAAAAAAAAACz/t2FxQIAAAAAAAAAAAAAACdJpynsFrOoMAAAAAAAAAD4JhBoAxAAAAAAAAAAAAAAhC8BAA=="
            )
            .expect("decode base64")
        );
    }

    #[test]
    fn test_extract_event_log_data_ignores_program_logs_that_look_like_exits() {
        let logs = vec![
            "Program JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4 invoke [1]".to_string(),
            "Program log: route failed, retrying".to_string(),
            "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK invoke [2]".to_string(),
            "Program log: Swap success".to_string(),
            "Program data: CSo=".to_string(),
            "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK success".to_string(),
            "Program JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4 success".to_string(),
        ];
        let events = |absolute_path: Vec<u8>| {
            let stack_height = absolute_path.len() as u32;
            create_metadata_from_logs(absolute_path, stack_height, logs.clone())
                .extract_event_log_data()
        };

        assert_eq!(events(vec![0, 0]), vec![vec![9, 42]]);
        assert!(events(vec![0]).is_empty());
    }

    #[test]
    fn test_extract_event_log_data_ignores_program_logs_shaped_like_exits_and_invokes() {
        let logs = vec![
            "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK invoke [1]".to_string(),
            "Program log: invoke [2]".to_string(),
            "Program log: success".to_string(),
            "Program log: failed: x".to_string(),
            "Program data: CSo=".to_string(),
            "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK success".to_string(),
        ];

        let events = create_metadata_from_logs(vec![0], 1, logs).extract_event_log_data();

        assert_eq!(events, vec![vec![9, 42]]);
    }

    fn extract_from_line(line: &str) -> Vec<Vec<u8>> {
        let logs = vec![
            "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK invoke [1]".to_string(),
            line.to_string(),
            "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK success".to_string(),
        ];

        create_metadata_from_logs(vec![0], 1, logs).extract_event_log_data()
    }

    #[test]
    fn test_extract_event_log_data_ignores_program_log_ending_in_base64_word() {
        assert!(extract_from_line("Program log: route failed, retrying").is_empty());
    }

    #[test]
    fn test_extract_event_log_data_ignores_program_log_instruction_name() {
        assert!(extract_from_line("Program log: Instruction: Swap").is_empty());
    }

    #[test]
    fn test_extract_event_log_data_ignores_base64_in_program_log() {
        assert!(extract_from_line("Program log: CSo=").is_empty());
    }

    #[test]
    fn test_extract_event_log_data_ignores_program_return() {
        assert!(extract_from_line("Program return: AAA CSo=").is_empty());
    }

    #[test]
    fn test_extract_event_log_data_returns_each_program_data_field() {
        assert_eq!(
            extract_from_line("Program data: CSo= Kg=="),
            vec![vec![9, 42], vec![42]]
        );
    }

    #[test]
    fn test_extract_event_log_data_handles_program_data_without_fields() {
        assert!(extract_from_line("Program data: ").is_empty());
    }

    #[test]
    fn test_extract_event_log_data_skips_only_the_invalid_program_data_field() {
        assert_eq!(
            extract_from_line("Program data: CSo= not-base64 Kg=="),
            vec![vec![9, 42], vec![42]]
        );
    }

    #[test]
    fn test_extract_event_log_data_treats_failed_program_as_exit() {
        let logs = vec![
            "Program JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4 invoke [1]".to_string(),
            "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK invoke [2]".to_string(),
            "Program CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK failed: custom program error: 0x1"
                .to_string(),
            "Program data: CSo=".to_string(),
        ];
        let events = |absolute_path: Vec<u8>| {
            let stack_height = absolute_path.len() as u32;
            create_metadata_from_logs(absolute_path, stack_height, logs.clone())
                .extract_event_log_data()
        };

        assert_eq!(events(vec![0]), vec![vec![9, 42]]);
        assert!(events(vec![0, 0]).is_empty());
    }

    #[test]
    fn test_extract_event_log_data_skips_inner_instructions_with_assumed_stack_heights() {
        use {
            solana_message::compiled_instruction::CompiledInstruction,
            solana_transaction_status::InnerInstruction,
        };

        let [router, swap, token] = [(); 3].map(|_| Pubkey::new_unique());
        let instruction = |program_id_index: u8| CompiledInstruction {
            program_id_index,
            accounts: vec![],
            data: vec![],
        };
        let events = |absolute_path: Vec<u8>, inner_programs: &[u8], stack_height: Option<u32>| {
            let logs = vec![
                format!("Program {router} invoke [1]"),
                "Program data: Kg==".to_string(),
                format!("Program {swap} invoke [2]"),
                format!("Program {token} invoke [3]"),
                format!("Program {token} success"),
                format!("Program {swap} success"),
                format!("Program {swap} invoke [2]"),
                "Program data: CSo=".to_string(),
                "Log truncated".to_string(),
            ];
            let mut metadata = create_metadata_with_message(
                absolute_path.clone(),
                absolute_path.len() as u32,
                logs,
                vec![router, swap],
                vec![instruction(0), instruction(0)],
            );
            let group = |index: u8, programs: &[u8], stack_height: Option<u32>| InnerInstructions {
                index,
                instructions: programs
                    .iter()
                    .map(|program| InnerInstruction {
                        instruction: instruction(*program),
                        stack_height,
                    })
                    .collect(),
            };
            let meta = &mut Arc::get_mut(&mut metadata.transaction_metadata)
                .expect("unique transaction metadata")
                .meta;
            meta.loaded_addresses.readonly = vec![token];
            meta.inner_instructions = Some(vec![
                group(0, inner_programs, stack_height),
                group(1, &[1], None),
            ]);
            metadata.extract_event_log_data()
        };

        assert_eq!(events(vec![0, 1], &[1, 2, 1], None), vec![vec![9, 42]]);
        assert!(events(vec![0, 1], &[1, 2, 1, 2], None).is_empty());
        assert_eq!(events(vec![0], &[1, 2, 1, 2], None), vec![vec![42]]);
        assert_eq!(
            events(vec![0, 1], &[1, 2, 1, 2], Some(2)),
            vec![vec![9, 42]]
        );
    }

    #[test]
    fn test_extract_event_log_data_with_precompile_offset() {
        use solana_message::compiled_instruction::CompiledInstruction;

        // Transaction structure:
        // ix 0: ComputeBudget (logs invoke [1])
        // ix 1: Ed25519 precompile (NO logs)
        // ix 2: target_program (logs invoke [1])
        //
        // Log positions (ignoring precompiles):
        // Position [0] = ComputeBudget
        // Position [1] = target_program (message index 2, but log position 1 due to 1
        // precompile)

        let compute_budget = Pubkey::new_unique();
        let ed25519 = Pubkey::from_str("Ed25519SigVerify111111111111111111111111111").unwrap();
        let target_program = Pubkey::new_unique();

        let logs = vec![
            "Program ComputeBudget111111111111111111111111111 invoke [1]".to_string(),
            "Program ComputeBudget111111111111111111111111111 success".to_string(),
            format!("Program {} invoke [1]", target_program),
            "Program data: dGVzdF9kYXRh".to_string(), // "test_data" in base64
            format!("Program {} success", target_program),
        ];

        let metadata = create_metadata_with_message(
            vec![2],
            1,
            logs,
            vec![
                Pubkey::new_unique(),
                compute_budget,
                ed25519,
                target_program,
            ],
            vec![
                CompiledInstruction {
                    program_id_index: 1,
                    accounts: vec![],
                    data: vec![],
                },
                CompiledInstruction {
                    program_id_index: 2,
                    accounts: vec![],
                    data: vec![],
                },
                CompiledInstruction {
                    program_id_index: 3,
                    accounts: vec![],
                    data: vec![],
                },
            ],
        );

        let extracted = metadata.extract_event_log_data();
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0], b"test_data");
    }

    #[test]
    fn test_extract_event_log_data_cpi_with_precompile_offset() {
        use solana_message::compiled_instruction::CompiledInstruction;

        // Transaction structure:
        // ix 0: ComputeBudget (logs invoke [1])
        // ix 1: Ed25519 precompile (NO logs)
        // ix 2: router_program (logs invoke [1])
        //   -> CPI to target_program (logs invoke [2])
        //
        // Log positions (ignoring precompiles):
        // Position [0] = ComputeBudget
        // Position [1] = router_program (message index 2, but log position 1 due to 1
        // precompile) Position [1, 0] = target_program CPI

        let compute_budget = Pubkey::new_unique();
        let ed25519 = Pubkey::from_str("Ed25519SigVerify111111111111111111111111111").unwrap();
        let router_program = Pubkey::new_unique();
        let target_program = Pubkey::new_unique();

        let logs = vec![
            "Program ComputeBudget111111111111111111111111111 invoke [1]".to_string(),
            "Program ComputeBudget111111111111111111111111111 success".to_string(),
            format!("Program {} invoke [1]", router_program),
            format!("Program {} invoke [2]", target_program),
            "Program data: Y3BpX2RhdGE=".to_string(), // "cpi_data" in base64
            format!("Program {} success", target_program),
            format!("Program {} success", router_program),
        ];

        let metadata = create_metadata_with_message(
            vec![2, 0],
            2,
            logs,
            vec![
                Pubkey::new_unique(),
                compute_budget,
                ed25519,
                router_program,
                target_program,
            ],
            vec![
                CompiledInstruction {
                    program_id_index: 1,
                    accounts: vec![],
                    data: vec![],
                },
                CompiledInstruction {
                    program_id_index: 2,
                    accounts: vec![],
                    data: vec![],
                },
                CompiledInstruction {
                    program_id_index: 3,
                    accounts: vec![],
                    data: vec![],
                },
            ],
        );

        let extracted = metadata.extract_event_log_data();
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0], b"cpi_data");
    }

    #[test]
    fn test_extract_event_log_data_cpi_with_multiple_precompiles_and_instructions() {
        use solana_message::compiled_instruction::CompiledInstruction;

        let compute_budget = Pubkey::new_unique();
        let ed25519 = Pubkey::from_str("Ed25519SigVerify111111111111111111111111111").unwrap();
        let secp256k1 = Pubkey::from_str("KeccakSecp256k11111111111111111111111111111").unwrap();
        let router_program = Pubkey::new_unique();
        let swap_program = Pubkey::new_unique();
        let token_program = Pubkey::new_unique();

        // Transaction structure:
        // ix 0: ComputeBudget (logs invoke [1])
        // ix 1: Ed25519 precompile
        // ix 2: Secp256k1 precompile
        // ix 3: Router program (logs invoke [1])
        //   -> CPI to swap_program (logs invoke [2])
        //      -> CPI to token_program (logs invoke [3])
        //   -> CPI to swap_program again (logs invoke [2])
        //
        // Log positions (ignoring precompiles):
        // Position [0] = ComputeBudget
        // Position [1] = Router (message index 3, but log position 1 due to 2
        // precompiles) Position [1, 0] = first swap CPI
        // Position [1, 0, 0] = token CPI inside first swap
        // Position [1, 1] = second swap CPI

        let logs = vec![
            "Program ComputeBudget111111111111111111111111111 invoke [1]".to_string(),
            "Program ComputeBudget111111111111111111111111111 success".to_string(),
            format!("Program {} invoke [1]", router_program),
            format!("Program {} invoke [2]", swap_program),
            format!("Program {} invoke [3]", token_program),
            "Program data: dG9rZW5fZGF0YQ==".to_string(), // "token_data" in base64
            format!("Program {} success", token_program),
            "Program data: c3dhcF9kYXRhXzE=".to_string(), // "swap_data_1" in base64
            format!("Program {} success", swap_program),
            format!("Program {} invoke [2]", swap_program),
            "Program data: c3dhcF9kYXRhXzI=".to_string(), // "swap_data_2" in base64
            format!("Program {} success", swap_program),
            "Program data: cm91dGVyX2RhdGE=".to_string(), // "router_data" in base64
            format!("Program {} success", router_program),
        ];

        let account_keys = vec![
            Pubkey::new_unique(),
            compute_budget,
            ed25519,
            secp256k1,
            router_program,
            swap_program,
            token_program,
        ];

        let instructions = vec![
            CompiledInstruction {
                program_id_index: 1,
                accounts: vec![],
                data: vec![],
            },
            CompiledInstruction {
                program_id_index: 2,
                accounts: vec![],
                data: vec![],
            },
            CompiledInstruction {
                program_id_index: 3,
                accounts: vec![],
                data: vec![],
            },
            CompiledInstruction {
                program_id_index: 4,
                accounts: vec![],
                data: vec![],
            },
        ];

        let router_metadata = create_metadata_with_message(
            vec![3],
            1,
            logs.clone(),
            account_keys.clone(),
            instructions.clone(),
        );
        let router_extracted = router_metadata.extract_event_log_data();
        assert_eq!(router_extracted.len(), 1);
        assert_eq!(router_extracted[0], b"router_data");

        let first_swap_metadata = create_metadata_with_message(
            vec![3, 0],
            2,
            logs.clone(),
            account_keys.clone(),
            instructions.clone(),
        );
        let first_swap_extracted = first_swap_metadata.extract_event_log_data();
        assert_eq!(first_swap_extracted.len(), 1);
        assert_eq!(first_swap_extracted[0], b"swap_data_1");

        let token_metadata = create_metadata_with_message(
            vec![3, 0, 0],
            3,
            logs.clone(),
            account_keys.clone(),
            instructions.clone(),
        );
        let token_extracted = token_metadata.extract_event_log_data();
        assert_eq!(token_extracted.len(), 1);
        assert_eq!(token_extracted[0], b"token_data");

        let second_swap_metadata = create_metadata_with_message(
            vec![3, 1],
            2,
            logs.clone(),
            account_keys.clone(),
            instructions.clone(),
        );
        let second_swap_extracted = second_swap_metadata.extract_event_log_data();
        assert_eq!(second_swap_extracted.len(), 1);
        assert_eq!(second_swap_extracted[0], b"swap_data_2");
    }

    #[test]
    fn test_extract_event_log_data_gives_a_precompile_no_events() {
        use solana_message::compiled_instruction::CompiledInstruction;

        let ed25519 = Pubkey::from_str("Ed25519SigVerify111111111111111111111111111").unwrap();
        let program = Pubkey::new_unique();
        let instruction = |program_id_index: u8| CompiledInstruction {
            program_id_index,
            accounts: vec![],
            data: vec![],
        };
        let logs = vec![
            format!("Program {program} invoke [1]"),
            "Program data: CSo=".to_string(),
            format!("Program {program} success"),
            format!("Program {program} invoke [1]"),
            "Program data: Kg==".to_string(),
            format!("Program {program} success"),
        ];
        let events = |index: u8| {
            create_metadata_with_message(
                vec![index],
                1,
                logs.clone(),
                vec![Pubkey::new_unique(), ed25519, program],
                vec![instruction(2), instruction(1), instruction(2)],
            )
            .extract_event_log_data()
        };

        assert_eq!(events(0), vec![vec![9, 42]]);
        assert!(events(1).is_empty());
        assert_eq!(events(2), vec![vec![42]]);
    }

    #[test]
    fn test_extract_event_log_data_after_a_precompile_that_logs() {
        let keccak = Pubkey::from_str("KeccakSecp256k11111111111111111111111111111").unwrap();
        let [first, second] = [(); 2].map(|_| Pubkey::new_unique());
        let logs = vec![
            format!("Program {keccak} invoke [1]"),
            format!("Program {keccak} success"),
            format!("Program {first} invoke [1]"),
            "Program data: CSo=".to_string(),
            format!("Program {first} success"),
            format!("Program {second} invoke [1]"),
            "Program data: Kg==".to_string(),
            format!("Program {second} success"),
        ];
        let events = |index: u8| {
            create_metadata_from_logs(vec![index], 1, logs.clone()).extract_event_log_data()
        };

        assert!(events(0).is_empty());
        assert_eq!(events(1), vec![vec![9, 42]]);
        assert_eq!(events(2), vec![vec![42]]);
    }

    #[test]
    fn test_extract_event_log_data_after_an_instruction_that_logs_nothing() {
        use solana_message::compiled_instruction::CompiledInstruction;

        let compute_budget =
            Pubkey::from_str("ComputeBudget111111111111111111111111111111").unwrap();
        let [first, second, inner] = [(); 3].map(|_| Pubkey::new_unique());
        let instruction = |program_id_index: u8| CompiledInstruction {
            program_id_index,
            accounts: vec![],
            data: vec![],
        };
        let logs = vec![
            format!("Program {first} invoke [1]"),
            "Program data: CSo=".to_string(),
            format!("Program {inner} invoke [2]"),
            "Program data: Kg==".to_string(),
            format!("Program {inner} success"),
            format!("Program {first} success"),
            format!("Program {second} invoke [1]"),
            "Program data: Kw==".to_string(),
            format!("Program {second} success"),
        ];
        let events = |absolute_path: Vec<u8>| {
            create_metadata_with_message(
                absolute_path.clone(),
                absolute_path.len() as u32,
                logs.clone(),
                vec![Pubkey::new_unique(), compute_budget, first, second, inner],
                vec![instruction(1), instruction(2), instruction(3)],
            )
            .extract_event_log_data()
        };

        assert!(events(vec![0]).is_empty());
        assert_eq!(events(vec![1]), vec![vec![9, 42]]);
        assert_eq!(events(vec![1, 0]), vec![vec![42]]);
        assert_eq!(events(vec![2]), vec![vec![43]]);
    }
}
