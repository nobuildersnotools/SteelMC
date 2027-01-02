//! Physics engine for entity movement with vanilla Minecraft parity.
//!
//! This module implements the core physics simulation for moving entities through
//! the world with proper collision detection, including:
//! - Step-up mechanics (climbing blocks ≤ `max_up_step` height)
//! - Sneak-edge prevention (staying on block edges while crouching)
//! - VoxelShape-based collision using AABB lists
//!
//! The implementation closely follows vanilla's `Entity.move()` method to ensure
//! 1:1 movement validation for anti-cheat purposes.

use std::sync::LazyLock;

use steel_registry::{
    REGISTRY,
    blocks::{BlockRef, block_state_ext::BlockStateExt},
    vanilla_blocks,
};
use steel_utils::{BlockStateId, Identifier};

pub mod collision;
pub(crate) mod entity_move;
pub mod movement_validation;
pub(crate) mod physics_state;
pub mod shapes;

// Public API
pub use collision::{
    CollisionWorld, WorldCollisionProvider, has_block_collision, has_collision,
    is_colliding_with_new_shapes,
};
pub(crate) use entity_move::move_entity;
pub use entity_move::{MoveResult, MoverType};
pub(crate) use movement_validation::ClientAuthoredMovementState;
pub use movement_validation::{
    MOVEMENT_ERROR_THRESHOLD, MovementCollisionValidation, movement_error_delta,
};
pub(crate) use physics_state::EntityPhysicsState;
pub use shapes::{collide, join_is_not_empty, merged_face_occludes, translate_shape};

/// Collision epsilon used for AABB deflation (vanilla constant).
pub const COLLISION_EPSILON: f64 = 1.0e-5;

/// Returns whether this block's collision behavior is owned by an extensible namespace.
pub(crate) fn block_has_extensible_collision_behavior(block: BlockRef) -> bool {
    block.key.namespace != Identifier::VANILLA_NAMESPACE
}

fn block_may_expand_collision_cursor(block: BlockRef, has_large_static_shape: bool) -> bool {
    block_has_extensible_collision_behavior(block)
        || block.config.dynamic_shape
        || block == &vanilla_blocks::MOVING_PISTON
        || has_large_static_shape
}

/// The state's collision behavior requires live reads around callbacks.
const EXTENSIBLE_COLLISION_BEHAVIOR: u8 = 1 << 0;
/// The state may require Vanilla's expanded block-collision cursor.
const EXPANDED_COLLISION_CURSOR: u8 = 1 << 1;

/// Collision flags by block state. Every collision query tests them for whole section palettes.
static COLLISION_FLAGS_BY_STATE: LazyLock<Box<[u8]>> = LazyLock::new(|| {
    REGISTRY
        .blocks
        .state_to_block_lookup
        .iter()
        .zip(0..=u16::MAX)
        .map(|(&block, state_id)| {
            let has_large_static_shape = BlockStateId(state_id)
                .get_static_collision_shape()
                .has_large_collision_shape();

            let mut flags = 0;
            if block_has_extensible_collision_behavior(block) {
                flags |= EXTENSIBLE_COLLISION_BEHAVIOR;
            }
            if block_may_expand_collision_cursor(block, has_large_static_shape) {
                flags |= EXPANDED_COLLISION_CURSOR;
            }
            flags
        })
        .collect()
});

fn state_has_collision_flag(state: BlockStateId, flag: u8) -> bool {
    let Some(flags) = COLLISION_FLAGS_BY_STATE.get(usize::from(state.0)) else {
        panic!("invalid block state id {}", state.0);
    };
    flags & flag != 0
}

/// Returns whether this state's collision behavior requires live reads around callbacks.
pub(crate) fn block_state_has_extensible_collision_behavior(state: BlockStateId) -> bool {
    state_has_collision_flag(state, EXTENSIBLE_COLLISION_BEHAVIOR)
}

/// Returns whether a state may require Vanilla's expanded block-collision cursor.
pub(crate) fn block_state_may_expand_collision_cursor(state: BlockStateId) -> bool {
    state_has_collision_flag(state, EXPANDED_COLLISION_CURSOR)
}

#[cfg(test)]
mod tests {
    use steel_registry::init_vanilla_registry;

    use super::*;

    #[test]
    fn collision_flags_match_every_registered_state() {
        init_vanilla_registry();

        let states = &REGISTRY.blocks.state_to_block_lookup;
        assert_eq!(COLLISION_FLAGS_BY_STATE.len(), states.len());
        for (&block, state) in states.iter().zip((0..=u16::MAX).map(BlockStateId)) {
            let has_large_static_shape = state
                .get_static_collision_shape()
                .has_large_collision_shape();
            assert_eq!(
                block_state_may_expand_collision_cursor(state),
                block_may_expand_collision_cursor(state.get_block(), has_large_static_shape),
                "{state:?} of {}",
                block.key
            );
            assert_eq!(
                block_state_has_extensible_collision_behavior(state),
                block_has_extensible_collision_behavior(state.get_block()),
                "{state:?} of {}",
                block.key
            );
        }
    }
}
