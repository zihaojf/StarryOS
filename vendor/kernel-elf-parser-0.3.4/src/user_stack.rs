//! Initialize the user stack for the application
//!
//! The structure of the user stack is described in the following figure:
//! position            content                     size (bytes) + comment
//!   ------------------------------------------------------------------------
//! stack pointer ->  [ argc = number of args ]     8
//!                   [ argv[0] (pointer) ]         8   (program name)
//!                   [ argv[1] (pointer) ]         8
//!                   [ argv[..] (pointer) ]        8 * x
//!                   [ argv[n - 1] (pointer) ]     8
//!                   [ argv[n] (pointer) ]         8   (= NULL)
//!                   [ envp[0] (pointer) ]         8
//!                   [ envp[1] (pointer) ]         8
//!                   [ envp[..] (pointer) ]        8
//!                   [ envp[term] (pointer) ]      8   (= NULL)
//!                   [ auxv[0] (Elf32_auxv_t) ]    16
//!                   [ auxv[1] (Elf32_auxv_t) ]    16
//!                   [ auxv[..] (Elf32_auxv_t) ]   16
//!                   [ auxv[term] (Elf32_auxv_t) ] 16  (= AT_NULL vector)
//!                   [ padding ]                   0 - 16
//!                   [ argument ASCIIZ strings ]   >= 0
//!                   [ environment ASCIIZ str. ]   >= 0
//!
//! (0xbffffff8)      [ end marker ]                8   (= NULL)
//!
//! (0xc0000000)      < bottom of stack >           0   (virtual)
//!
//! More details can be found in the link: <https://articles.manugarg.com/aboutelfauxiliaryvectors.html>

use alloc::{string::String, vec::Vec};

use zerocopy::IntoBytes;

use crate::auxv::{AuxEntry, AuxType};

/// Generate initial stack frame for user stack
///
/// # Arguments
///
/// * `args` - Arguments of the application
/// * `envs` - Environment variables of the application
/// * `auxv` - Auxiliary vectors of the application
/// * `sp`   - Highest address of the stack
///
/// # Return
///
/// * [`Vec<u8>`] - Initial stack frame of the application
///
/// # Notes
///
/// The detailed format is described in <https://articles.manugarg.com/aboutelfauxiliaryvectors.html>
pub fn app_stack_region(args: &[String], envs: &[String], auxv: &[AuxEntry], sp: usize) -> Vec<u8> {
    const WORD: usize = size_of::<usize>();
    const RANDOM: &[u8; 16] = b"0123456789abcdef";
    let strings_len = |list: &[String]| list.iter().map(|s| s.len() + 1).sum::<usize>();
    let random_addr = sp - RANDOM.len();
    let args_top = random_addr - strings_len(envs);
    let strings_start = args_top - strings_len(args);
    let need_random = !auxv.iter().any(|e| e.get_type() == AuxType::RANDOM);
    let need_execfn = !auxv.iter().any(|e| e.get_type() == AuxType::EXECFN);
    let need_null = auxv.last().is_none_or(|e| e.get_type() != AuxType::NULL);
    let aux_count = auxv.len() + need_random as usize + need_execfn as usize + need_null as usize;
    let table_size = (args.len() + envs.len() + 3) * WORD + aux_count * size_of::<AuxEntry>();
    let base = (strings_start - table_size) & !15;

    // Generate pointers from the same descending string layout as the
    // loader, then emit the entire image forwards in one exact-size buffer.
    let mut data = Vec::with_capacity(sp - base);
    data.extend_from_slice(args.len().as_bytes());
    for (list, mut top) in [(args, args_top), (envs, random_addr)] {
        for value in list {
            top -= value.len() + 1;
            data.extend_from_slice(top.as_bytes());
        }
        data.extend_from_slice(0usize.as_bytes());
    }
    if need_execfn {
        // An empty argv has no first pointer. Give AT_EXECFN its own
        // empty string in the zero value of AT_NULL in that case.
        let execfn = args.first().map_or(base + table_size - WORD, |arg| {
            args_top - arg.len() - 1
        });
        data.extend_from_slice(AuxEntry::new(AuxType::EXECFN, execfn).as_bytes());
    }
    if need_random {
        data.extend_from_slice(AuxEntry::new(AuxType::RANDOM, random_addr).as_bytes());
    }
    data.extend_from_slice(auxv.as_bytes());
    if need_null {
        data.extend_from_slice(AuxEntry::new(AuxType::NULL, 0).as_bytes());
    }
    debug_assert_eq!(data.len(), table_size);
    data.resize(strings_start - base, 0);
    for value in args.iter().rev().chain(envs.iter().rev()) {
        data.extend_from_slice(value.as_bytes());
        data.push(0);
    }
    data.extend_from_slice(RANDOM);
    debug_assert_eq!(data.len(), sp - base);
    data
}
