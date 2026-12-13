/* The network core's hottest code in IRAM (build.rs includes this script in esp-hal's
   linkall.x; STATION_IRAM_HOT=off leaves it out). Code in IRAM does not go through the PRO
   CPU's cache, which then holds less of what a call's reading competes with: PSRAM data and
   the rest of the code. What it is, from the profile of a call's discard
   (docs/decisions/image-size.md): the record cipher's loops (crates/chachapoly: ChaCha20's
   block, the pass over a record (aligned, and one byte off as a TLS record's data is),
   Poly1305's blocks; once-a-record calls stay in flash), the network task's poll and what
   crate netrun instantiates for it (the receive loop and the station's own IPv4 and TCP glue),
   our TCP (crates/nettcp:
   the segment parser and checksum, a connection's input, reader and output, instantiated in
   netrun) and the radio driver's receive callback, queue and semaphores. And MbedTLS's
   elliptic-curve arithmetic, the whole of a TLS handshake's time on this chip
   (docs/decisions/tls-handshake.md): the bignum's inner loops, the P-256/P-384 reductions, the
   point doubling and addition and the comb multiplication. In flash its speed depended on
   where the linker happened to put it (the same handshake took 0.84, 0.91 or 1.47 s in three
   images that differed elsewhere: the cache's sets). Each function's literal pool stays
   in front of its code (one group per pattern: L32R reaches backwards only). */
SECTIONS {
  .rwtext.hot : ALIGN(4)
  {
    *(.literal.*10chachapoly6xtensa14chacha20_block .text.*10chachapoly6xtensa14chacha20_block)
    *(.literal.*10chachapoly8crypt_atKj0_* .text.*10chachapoly8crypt_atKj0_*)
    *(.literal.*10chachapoly8crypt_atKj1_* .text.*10chachapoly8crypt_atKj1_*)
    *(.literal.*10chachapoly11poly_blocks .text.*10chachapoly11poly_blocks)
    *(.literal.*10chachapoly6xtensa14poly1305_words .text.*10chachapoly6xtensa14poly1305_words)
    *(.literal.*15___net_task_task30___net_task_task_inner_function0E4poll* .text.*15___net_task_task30___net_task_task_inner_function0E4poll*)
    *(.literal.*6netrun .text.*6netrun)
    *(.literal.*6nettcp4wire* .text.*6nettcp4wire*)
    *(.literal.*6nettcp4conn* .text.*6nettcp4conn*)
    *(.literal.*6nettcp4ring* .text.*6nettcp4ring*)
    *(.literal.*6nettcp*9Neighbors* .text.*6nettcp*9Neighbors*)
    *(.literal.*nettcp..conn..Conn* .text.*nettcp..conn..Conn*)
    *(.literal.*9esp_radio4wifi11recv_cb_sta .text.*9esp_radio4wifi11recv_cb_sta)
    *(.literal.*CompatSemaphore*18take_with_deadline .text.*CompatSemaphore*18take_with_deadline)
    *(.literal.*CompatSemaphore*4give .text.*CompatSemaphore*4give)
    *(.literal.*CompatQueue*26send_to_back_with_deadline .text.*CompatQueue*26send_to_back_with_deadline)
    *(.literal.*CompatQueue*21receive_with_deadline .text.*CompatQueue*21receive_with_deadline)
    *(.literal.esp_rtos_queue_try_send_to_back_from_isr .text.esp_rtos_queue_try_send_to_back_from_isr)
    *(.literal.mbedtls_mpi_core_mla .literal.mbedtls_mpi_core_mla$* .text.mbedtls_mpi_core_mla .text.mbedtls_mpi_core_mla$*)
    *(.literal.mbedtls_mpi_core_montmul .literal.mbedtls_mpi_core_montmul$* .text.mbedtls_mpi_core_montmul .text.mbedtls_mpi_core_montmul$*)
    *(.literal.mbedtls_mpi_core_add .literal.mbedtls_mpi_core_add$* .text.mbedtls_mpi_core_add .text.mbedtls_mpi_core_add$*)
    *(.literal.mbedtls_mpi_core_sub .literal.mbedtls_mpi_core_sub$* .text.mbedtls_mpi_core_sub .text.mbedtls_mpi_core_sub$*)
    *(.literal.mbedtls_mpi_core_add_if .literal.mbedtls_mpi_core_add_if$* .text.mbedtls_mpi_core_add_if .text.mbedtls_mpi_core_add_if$*)
    *(.literal.mbedtls_mpi_core_shift_l .literal.mbedtls_mpi_core_shift_l$* .text.mbedtls_mpi_core_shift_l .text.mbedtls_mpi_core_shift_l$*)
    *(.literal.mbedtls_mpi_core_shift_r .literal.mbedtls_mpi_core_shift_r$* .text.mbedtls_mpi_core_shift_r .text.mbedtls_mpi_core_shift_r$*)
    *(.literal.mbedtls_mpi_core_cond_assign .literal.mbedtls_mpi_core_cond_assign$* .text.mbedtls_mpi_core_cond_assign .text.mbedtls_mpi_core_cond_assign$*)
    *(.literal.mbedtls_mpi_core_cond_swap .literal.mbedtls_mpi_core_cond_swap$* .text.mbedtls_mpi_core_cond_swap .text.mbedtls_mpi_core_cond_swap$*)
    *(.literal.mbedtls_mpi_mul_mpi .literal.mbedtls_mpi_mul_mpi$* .text.mbedtls_mpi_mul_mpi .text.mbedtls_mpi_mul_mpi$*)
    *(.literal.mbedtls_mpi_add_mpi .literal.mbedtls_mpi_add_mpi$* .text.mbedtls_mpi_add_mpi .text.mbedtls_mpi_add_mpi$*)
    *(.literal.mbedtls_mpi_sub_mpi .literal.mbedtls_mpi_sub_mpi$* .text.mbedtls_mpi_sub_mpi .text.mbedtls_mpi_sub_mpi$*)
    *(.literal.mbedtls_mpi_add_abs .literal.mbedtls_mpi_add_abs$* .text.mbedtls_mpi_add_abs .text.mbedtls_mpi_add_abs$*)
    *(.literal.mbedtls_mpi_sub_abs .literal.mbedtls_mpi_sub_abs$* .text.mbedtls_mpi_sub_abs .text.mbedtls_mpi_sub_abs$*)
    *(.literal.mbedtls_mpi_cmp_mpi .literal.mbedtls_mpi_cmp_mpi$* .text.mbedtls_mpi_cmp_mpi .text.mbedtls_mpi_cmp_mpi$*)
    *(.literal.mbedtls_mpi_cmp_abs .literal.mbedtls_mpi_cmp_abs$* .text.mbedtls_mpi_cmp_abs .text.mbedtls_mpi_cmp_abs$*)
    *(.literal.mbedtls_mpi_cmp_int .literal.mbedtls_mpi_cmp_int$* .text.mbedtls_mpi_cmp_int .text.mbedtls_mpi_cmp_int$*)
    *(.literal.mbedtls_mpi_copy .literal.mbedtls_mpi_copy$* .text.mbedtls_mpi_copy .text.mbedtls_mpi_copy$*)
    *(.literal.mbedtls_mpi_grow .literal.mbedtls_mpi_grow$* .text.mbedtls_mpi_grow .text.mbedtls_mpi_grow$*)
    *(.literal.mbedtls_mpi_lset .literal.mbedtls_mpi_lset$* .text.mbedtls_mpi_lset .text.mbedtls_mpi_lset$*)
    *(.literal.mbedtls_mpi_shift_l .literal.mbedtls_mpi_shift_l$* .text.mbedtls_mpi_shift_l .text.mbedtls_mpi_shift_l$*)
    *(.literal.mbedtls_mpi_shift_r .literal.mbedtls_mpi_shift_r$* .text.mbedtls_mpi_shift_r .text.mbedtls_mpi_shift_r$*)
    *(.literal.mbedtls_mpi_mul_int .literal.mbedtls_mpi_mul_int$* .text.mbedtls_mpi_mul_int .text.mbedtls_mpi_mul_int$*)
    *(.literal.mbedtls_mpi_safe_cond_assign .literal.mbedtls_mpi_safe_cond_assign$* .text.mbedtls_mpi_safe_cond_assign .text.mbedtls_mpi_safe_cond_assign$*)
    *(.literal.mbedtls_mpi_safe_cond_swap .literal.mbedtls_mpi_safe_cond_swap$* .text.mbedtls_mpi_safe_cond_swap .text.mbedtls_mpi_safe_cond_swap$*)
    *(.literal.mbedtls_mpi_init .literal.mbedtls_mpi_init$* .text.mbedtls_mpi_init .text.mbedtls_mpi_init$*)
    *(.literal.mbedtls_mpi_free .literal.mbedtls_mpi_free$* .text.mbedtls_mpi_free .text.mbedtls_mpi_free$*)
    *(.literal.mbedtls_mpi_add_int .literal.mbedtls_mpi_add_int$* .text.mbedtls_mpi_add_int .text.mbedtls_mpi_add_int$*)
    *(.literal.mbedtls_mpi_sub_int .literal.mbedtls_mpi_sub_int$* .text.mbedtls_mpi_sub_int .text.mbedtls_mpi_sub_int$*)
    *(.literal.mbedtls_mpi_bitlen .literal.mbedtls_mpi_bitlen$* .text.mbedtls_mpi_bitlen .text.mbedtls_mpi_bitlen$*)
    *(.literal.mbedtls_mpi_get_bit .literal.mbedtls_mpi_get_bit$* .text.mbedtls_mpi_get_bit .text.mbedtls_mpi_get_bit$*)
    *(.literal.mbedtls_mpi_mul_mod .literal.mbedtls_mpi_mul_mod$* .text.mbedtls_mpi_mul_mod .text.mbedtls_mpi_mul_mod$*)
    *(.literal.mbedtls_mpi_sub_mod .literal.mbedtls_mpi_sub_mod$* .text.mbedtls_mpi_sub_mod .text.mbedtls_mpi_sub_mod$*)
    *(.literal.mbedtls_mpi_shift_l_mod .literal.mbedtls_mpi_shift_l_mod$* .text.mbedtls_mpi_shift_l_mod .text.mbedtls_mpi_shift_l_mod$*)
    *(.literal.mbedtls_mpi_add_mod .literal.mbedtls_mpi_add_mod$* .text.mbedtls_mpi_add_mod .text.mbedtls_mpi_add_mod$*)
    *(.literal.ecp_double_jac .literal.ecp_double_jac$* .text.ecp_double_jac .text.ecp_double_jac$*)
    *(.literal.ecp_add_mixed .literal.ecp_add_mixed$* .text.ecp_add_mixed .text.ecp_add_mixed$*)
    *(.literal.ecp_modp .literal.ecp_modp$* .text.ecp_modp .text.ecp_modp$*)
    *(.literal.ecp_mod_p256 .literal.ecp_mod_p256$* .text.ecp_mod_p256 .text.ecp_mod_p256$*)
    *(.literal.ecp_mod_p384 .literal.ecp_mod_p384$* .text.ecp_mod_p384 .text.ecp_mod_p384$*)
    *(.literal.ecp_select_comb .literal.ecp_select_comb$* .text.ecp_select_comb .text.ecp_select_comb$*)
    *(.literal.ecp_normalize_jac .literal.ecp_normalize_jac$* .text.ecp_normalize_jac .text.ecp_normalize_jac$*)
    *(.literal.ecp_normalize_jac_many .literal.ecp_normalize_jac_many$* .text.ecp_normalize_jac_many .text.ecp_normalize_jac_many$*)
    *(.literal.ecp_randomize_jac .literal.ecp_randomize_jac$* .text.ecp_randomize_jac .text.ecp_randomize_jac$*)
    *(.literal.ecp_mul_comb .literal.ecp_mul_comb$* .text.ecp_mul_comb .text.ecp_mul_comb$*)
    *(.literal.ecp_mul_comb_core .literal.ecp_mul_comb_core$* .text.ecp_mul_comb_core .text.ecp_mul_comb_core$*)
    . = ALIGN(4);
  } > RWTEXT
}
INSERT AFTER .rwtext;
