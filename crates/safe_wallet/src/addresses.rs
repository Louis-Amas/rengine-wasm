use alloy::primitives::{address, fixed_bytes, Address, FixedBytes};


pub const SAFE_SINGLETON: Address = address!("Ff51A5898e281Db6DfC7855790607438dF2ca44b");

pub const SAFE_L2_SINGLETON: Address = address!("Edd160fEBBD92E350D4D398fb636302fccd67C7e");

pub const SAFE_PROXY_FACTORY: Address = address!("14F2982D601c9458F93bd70B218933A6f8165e7b");

pub const MULTI_SEND: Address = address!("218543288004CD07832472D464648173c77D7eB7");

pub const MULTI_SEND_CALL_ONLY: Address = address!("A83c336B20401Af773B6219BA5027174338D1836");


pub const MULTI_SEND_V130: Address = address!("A238CBeb142c10Ef7Ad8442C6D1f9E89e07e7761");

pub const MULTI_SEND_CALL_ONLY_V130: Address = address!("40A2aCCbd92BCA938b02010E17A5b8929b49130D");

pub const MULTI_SEND_V130_EIP155: Address = address!("998739BFdAAdde7C933B942a68053933098f9EDa");

pub const MULTI_SEND_CALL_ONLY_V130_EIP155: Address =
    address!("A1dabEF33b3B82c7814B6D82A79e50F4AC44102B");

pub const SAFE_SINGLETON_V130: Address = address!("d9Db270c1B5E3Bd161E8c8503c55cEABeE709552");

pub const SAFE_L2_SINGLETON_V130: Address = address!("3E5c63644E683549055b9Be8653de26E0B4CD36E");

pub const SAFE_PROXY_FACTORY_V130: Address = address!("a6B71E26C5e0845f74c812102Ca7114b6a896AB2");


pub const COMPATIBILITY_FALLBACK_HANDLER_V130: Address =
    address!("f48f2B2d2a534e402487b3ee7C18c33Aec0Fe5e4");


pub const FALLBACK_HANDLER_STORAGE_SLOT: FixedBytes<32> =
    fixed_bytes!("6c9a6c4a39284e37ed1cf53d337577d14212a4870fb976a4366c693b939918d5");


#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeploymentVariant {
    #[default]
    Canonical,
    Eip155,
}


#[derive(Debug, Clone)]
pub struct SafeAddresses {
    pub multi_send: Address,
    pub multi_send_call_only: Address,
    pub safe_singleton: Address,
    pub safe_l2_singleton: Address,
    pub proxy_factory: Address,
}

impl Default for SafeAddresses {
    fn default() -> Self {
        Self::canonical()
    }
}

impl SafeAddresses {

    pub const fn canonical() -> Self {
        Self {
            multi_send: MULTI_SEND,
            multi_send_call_only: MULTI_SEND_CALL_ONLY,
            safe_singleton: SAFE_SINGLETON,
            safe_l2_singleton: SAFE_L2_SINGLETON,
            proxy_factory: SAFE_PROXY_FACTORY,
        }
    }


    pub const fn v130() -> Self {
        Self {
            multi_send: MULTI_SEND_V130,
            multi_send_call_only: MULTI_SEND_CALL_ONLY_V130,
            safe_singleton: SAFE_SINGLETON_V130,
            safe_l2_singleton: SAFE_L2_SINGLETON_V130,
            proxy_factory: SAFE_PROXY_FACTORY_V130,
        }
    }


    pub const fn eip155() -> Self {
        Self {
            multi_send: MULTI_SEND_V130_EIP155,
            multi_send_call_only: MULTI_SEND_CALL_ONLY_V130_EIP155,
            safe_singleton: SAFE_SINGLETON_V130,
            safe_l2_singleton: SAFE_L2_SINGLETON_V130,
            proxy_factory: SAFE_PROXY_FACTORY_V130,
        }
    }
}


pub const fn get_safe_addresses(_chain_id: u32) -> SafeAddresses {
    SafeAddresses::canonical()
}


pub const fn get_safe_addresses_with_variant(
    _chain_id: u32,
    variant: DeploymentVariant,
) -> SafeAddresses {
    match variant {
        DeploymentVariant::Canonical => SafeAddresses::canonical(),
        DeploymentVariant::Eip155 => SafeAddresses::eip155(),
    }
}


pub const fn get_multi_send_call_only_address(_chain_id: u32) -> Address {
    MULTI_SEND_CALL_ONLY
}


pub const fn get_multi_send_address(_chain_id: u32) -> Address {
    MULTI_SEND
}
